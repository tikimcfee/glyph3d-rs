//! `wgpu` multi-output 3D compositor backend (behind the `wgpu` feature).
//!
//! One [`StageCompositor`] shares a central `Arc<Mutex<DerivedPipelines>>` and
//! `Arc<Mutex<SharedGlyphAtlas>>` (with `StageApp`, `WorldFieldHost`, and `Scene3DProvider`),
//! alongside Stage's own shape/quad/cached-atlas pipelines, registered slab textures, and
//! per-window terminal caches. Each [`StageCompositor::render`] call draws one [`ComposeFrame`]
//! into one [`StageTarget`]:
//!
//! 1. **Optional lazy glyph bake pass** (`stage_glyph_bake`, only when `CachedAtlas` is active
//!    and new tiles missed) — bakes monochrome coverage via unified `DerivedPipelines`
//!    (`PipeMode::Mask`) + `SharedGlyphAtlas` into the lazily allocated `R8Unorm` cache.
//! 2. **World pass** (`stage_world`) — colour and reverse-Z depth cleared (`0.0`); optional floor
//!    grid; then every window slab back-to-front: backing panel, `Below` overlays, terminal fills
//!    (`stage_shapes.wgsl` `SHAPE_MODE_HARD_RECT = 4.0`) right before terminal ink (`DerivedField`
//!    or `CachedAtlas` + `DerivedField` emoji/oversized overflow), textured quad, `Above`
//!    overlays, slab/titlebar `UiText` (`DerivedField`), outset frame, hazard warning; then
//!    popups and drag hint.
//! 3. **HUD pass** (`stage_hud`) — colour kept, depth cleared to `0.0` again, `frame.hud_layers`
//!    drawn in screen-space ortho (`+Y` down for shapes/cached tiles, matching `+Y` up ortho for
//!    unified `DerivedField` text).
//!
//! Both the desktop 3-bind-group path (`@group(0)` frame/groups/clip_boxes, `@group(1)`
//! `SharedGlyphAtlas`, `@group(2)` per-field/chunk) and the GLES 3.1 zero-storage-buffer downlevel
//! path (`@group(0)` dynamic 256 B `GlesDrawUniform`, `@group(1)` `SharedGlyphAtlas`, vertex slot
//! 0 `DerivedSlot`) share 100% of the unified glyph shader and atlas.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use glam::{Mat4, Vec3};
use glyph_field::{
    split_at_chunks, FieldFrameResources, FieldLayouts, FieldParams, FieldTargets, Footprint,
    GlesDrawUniform, GlesFrameResources, GlyphField, GlyphFieldGpu, GroupRow, ItemParamsGpu,
    PipeMode as FieldPipeMode, SyncStats, FIELD_FLAG_BAKE_SQRT, FIELD_FLAG_DEBUG_OVERDRAW,
    GROUP_ATLAS, GROUP_FRAME,
};
use glyph_field_derived::{DerivedField, DerivedFieldGpu, DerivedPipelines, DerivedSlot};
use glyph_font::{
    FamilyId, FontAtlas, FontSource, FontSpec, GlyphCacheAtlas, GlyphCacheSync, PendingGlyphBake,
};
use glyph_gpu::gpu::GpuContext;
use glyph_port::{DebugOverlayFlags, StageShaderKind};
use glyph_text::SharedGlyphAtlas;
use glyph_ui::ThemeTokens;
use glyph_wm::{CameraProjection, ClipBox, WindowId};
use serde::{Deserialize, Serialize};

use crate::batch::{
    floor_grid, floor_model, hud_view_proj, hud_view_proj_y_up, push_text_unified_with_scratch,
    push_ui_rects, CellInstance, DrawUniform, FieldCameraUniform, ShapeInstance, StageFont,
    StageFontMetrics, TextRenderConfig, DRAW_UNIFORM_SIZE, FLAG_DEBUG_OVERDRAW,
};
use crate::fonts::{load_stage_font, load_stage_font_with_family_weight_and_emoji};
use crate::frame::{ComposeFrame, GlyphRenderMode};
use crate::gpu_import;
use crate::shaders::{
    GLYPH_FIELD_DERIVED_WGSL, STAGE_CELLS_CACHED_WGSL, STAGE_QUAD_NV12_WGSL, STAGE_QUAD_WGSL,
    STAGE_SHAPES_WGSL,
};

mod debug;
mod pipelines;
mod reload;
mod terminal;
mod window;

use pipelines::{
    PipeKey, PipeKind, PipeMode, PipelineFactory, Pipelines, CACHED_KEY, NORMAL_SET,
    NV12_NORMAL_SET, NV12_OVERDRAW_KEY, OVERDRAW_CACHED_KEY, OVERDRAW_SET, OVERLAY_KEY,
};
use terminal::{CellScratch, TermCache};
use window::{PlanPass, WindowBatchScratch};

/// Reverse-Z depth format shared by all `glyph-compose` output targets.
pub const STAGE_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Colour format [`StageCompositor::render_to_rgba`] renders and reads back.
pub const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// How long a readback waits for the device before treating it as hung.
const READBACK_WAIT: Duration = Duration::from_secs(30);

/// Wall-clock time a terminal cache may go undrawn (on every output) before it is dropped.
const TERMINAL_CACHE_IDLE_EVICT: Duration = Duration::from_secs(10);

/// Block capacity for the per-frame `UiText` `DerivedField`.
const UI_FIELD_BLOCK_SLOTS: usize = 65_536;

/// Maximum passes packed into a single [`StageCompositor::render_batch`] sub-batch before
/// splitting into another submit (caps the double-buffered slot ring at `2 * 16 = 32` slots).
const MAX_BATCH_SUB_PASSES: usize = 16;

/// Number of rotating bake-upload buffer slots owned by [`GlyphCacheGpu`] so consecutive
/// `stage_glyph_bake` submits never overwrite in-flight Freedreno GLES 3.1 TBDR vertex/uniform
/// buffers before the previous submit finishes executing.
const GLYPH_BAKE_RING_SLOTS: usize = 4;

/// Output render target views supplied by `glyph-host` (one per OS window/monitor).
pub struct StageTarget<'a> {
    pub color_view: &'a wgpu::TextureView,
    pub depth_view: &'a wgpu::TextureView,
    pub color_format: wgpu::TextureFormat,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
}

/// One target + frame pair submitted inside [`StageCompositor::render_batch`].
pub struct StageBatchPass<'a> {
    pub target: StageTarget<'a>,
    pub frame: ComposeFrame<'a>,
    /// When `true`, preserves existing colour contents of `target` (like
    /// [`StageCompositor::render_over_background`]) while still clearing depth.
    pub preserve_background: bool,
}

impl<'a> StageBatchPass<'a> {
    /// Create a standard batch pass that clears `target` to `frame.clear_color`.
    #[must_use]
    pub const fn new(target: StageTarget<'a>, frame: ComposeFrame<'a>) -> Self {
        Self {
            target,
            frame,
            preserve_background: false,
        }
    }

    /// Create a batch pass that composites over existing colour contents of `target`.
    #[must_use]
    pub const fn over_background(target: StageTarget<'a>, frame: ComposeFrame<'a>) -> Self {
        Self {
            target,
            frame,
            preserve_background: true,
        }
    }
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

/// ITU-R BT.709 Y'CbCr sample range for 2-plane NV12 (`R8Unorm` Y + `Rg8Unorm` UV) frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Nv12ColorRange {
    /// Video/limited range (`Y` in `[16..235]`, `Cb/Cr` in `[16..240]`, default for HW decoders).
    #[default]
    Limited,
    /// Full/PC range (`Y`, `Cb`, `Cr` in `[0..255]`, chroma centered at `128`).
    Full,
}

/// What the last [`StageCompositor::render`] did (for tests, HUD diagnostics and perf logs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposeStats {
    /// Draw uniform slots used.
    pub draws: u32,
    /// Shape instances drawn (world + HUD chrome/UI rects).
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

impl ComposeStats {
    fn accumulate(&mut self, other: Self) {
        self.draws = self.draws.saturating_add(other.draws);
        self.shape_instances = self.shape_instances.saturating_add(other.shape_instances);
        self.cell_instances = self.cell_instances.saturating_add(other.cell_instances);
        self.terminal_uploads = self.terminal_uploads.saturating_add(other.terminal_uploads);
        self.terminal_rows_rebuilt = self
            .terminal_rows_rebuilt
            .saturating_add(other.terminal_rows_rebuilt);
        self.terminal_instances = self
            .terminal_instances
            .saturating_add(other.terminal_instances);
        self.glyph_texels_uploaded = self
            .glyph_texels_uploaded
            .saturating_add(other.glyph_texels_uploaded);
        self.glyph_cache_bakes = self
            .glyph_cache_bakes
            .saturating_add(other.glyph_cache_bakes);
        self.missing_textures = self.missing_textures.saturating_add(other.missing_textures);
    }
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
    pub pass: Cow<'static, str>,
    pub kind: Cow<'static, str>,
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

/// A vertex/uniform/storage buffer that grows (doubling) to fit what is written to it.
pub(super) struct GrowBuffer {
    pub buf: wgpu::Buffer,
    pub cap: u64,
    usage: wgpu::BufferUsages,
    label: &'static str,
}

impl GrowBuffer {
    pub fn new(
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
    pub fn write(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, bytes: &[u8]) -> bool {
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

/// Desktop `@group(0)` storage-buffer frame bindings shared by world and HUD `DerivedField` draws.
struct DesktopFieldFrame {
    groups_buf: GrowBuffer,
    clip_boxes_buf: GrowBuffer,
    world_frame_bg: wgpu::BindGroup,
    hud_frame_bg: wgpu::BindGroup,
    uploaded_groups: Vec<u8>,
    uploaded_clip_boxes: Vec<u8>,
}

/// GLES 3.1 `@group(0)` dynamic-uniform frame bindings (0 storage buffers anywhere).
struct GlesFieldFrame {
    draw_buf: GrowBuffer,
    world_frame_bg: wgpu::BindGroup,
    hud_frame_bg: wgpu::BindGroup,
    uploaded_draws: Vec<u8>,
}

/// Disjoint per-pass GPU upload buffers for one [`StageCompositor`] render pass.
///
/// Single-pass [`StageCompositor::render`] allocates only slot 0 (zero extra VRAM).
/// [`StageCompositor::render_batch`] lazily grows a double-buffered ring of slots so multiple
/// offscreen passes encode into one `CommandEncoder` + one `queue.submit()` and back-to-back
/// submits never overwrite in-flight uniform/vertex/field buffers on Freedreno GLES 3.1 TBDR.
pub(super) struct FrameBuffers {
    world_camera_buf: wgpu::Buffer,
    hud_camera_buf: wgpu::Buffer,
    field_params_buf: wgpu::Buffer,
    uploaded_world_cam: Option<[u8; std::mem::size_of::<FieldCameraUniform>()]>,
    uploaded_hud_cam: Option<[u8; std::mem::size_of::<FieldCameraUniform>()]>,
    uploaded_field_params: Option<[u8; std::mem::size_of::<FieldParams>()]>,
    desktop_frame: Option<DesktopFieldFrame>,
    gles_frame: Option<GlesFieldFrame>,
    ui_field: DerivedField,
    ui_field_gpu: DerivedFieldGpu,
    ui_desktop_tables: bool,
    ui_item_table_cap: usize,
    uploaded_ui_items: Vec<u8>,
    uploaded_ui_slots: Vec<u8>,
    draw_buf: GrowBuffer,
    draw_bind_group: wgpu::BindGroup,
    uploaded_draws: Vec<u8>,
    shape_buf: GrowBuffer,
    uploaded_shapes: Vec<u8>,
    cached_cell_buf: GrowBuffer,
    uploaded_cached_cells: Vec<u8>,
}

impl FrameBuffers {
    #[expect(
        clippy::too_many_arguments,
        reason = "allocates one self-contained per-pass GPU upload slot from compositor layouts"
    )]
    fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layouts: &FieldLayouts,
        draw_bgl: &wgpu::BindGroupLayout,
        draw_stride: u64,
        gles_draw_stride: u32,
        gles_downlevel: bool,
        primary: bool,
    ) -> Self {
        let cam_size = std::mem::size_of::<FieldCameraUniform>() as u64;
        let world_camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose world field camera"),
            size: cam_size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let hud_camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose hud field camera"),
            size: cam_size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let field_params_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose field params"),
            size: std::mem::size_of::<FieldParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let supports_desktop = layouts.has_desktop_layouts();
        let desktop_frame = supports_desktop.then(|| {
            let groups_buf = GrowBuffer::new(
                device,
                "glyph-compose field groups",
                wgpu::BufferUsages::STORAGE,
                64 * std::mem::size_of::<GroupRow>() as u64,
            );
            let clip_boxes_buf = GrowBuffer::new(
                device,
                "glyph-compose field clip boxes",
                wgpu::BufferUsages::STORAGE,
                16 * 64,
            );
            let world_frame_bg = layouts.create_frame_bind_group(
                device,
                "glyph-compose world field bg (g0)",
                &FieldFrameResources {
                    camera: &world_camera_buf,
                    params: &field_params_buf,
                    groups: &groups_buf.buf,
                    clip_boxes: &clip_boxes_buf.buf,
                },
            );
            let hud_frame_bg = layouts.create_frame_bind_group(
                device,
                "glyph-compose hud field bg (g0)",
                &FieldFrameResources {
                    camera: &hud_camera_buf,
                    params: &field_params_buf,
                    groups: &groups_buf.buf,
                    clip_boxes: &clip_boxes_buf.buf,
                },
            );
            DesktopFieldFrame {
                groups_buf,
                clip_boxes_buf,
                world_frame_bg,
                hud_frame_bg,
                uploaded_groups: Vec::new(),
                uploaded_clip_boxes: Vec::new(),
            }
        });
        let gles_frame = gles_downlevel.then(|| {
            create_gles_field_frame(
                device,
                layouts,
                &world_camera_buf,
                &hud_camera_buf,
                &field_params_buf,
                gles_draw_stride,
            )
        });
        let ui_initial_cap = if primary { 4096 } else { 256 };
        let ui_field = DerivedField::new_empty_with_capacity(
            ui_initial_cap,
            UI_FIELD_BLOCK_SLOTS,
            &[ItemParamsGpu::default()],
        );
        let ui_field_gpu =
            DerivedFieldGpu::new_with_layouts(device, queue, &ui_field, layouts, READBACK_WAIT);
        let draw_initial_slots = if primary { 64 } else { 16 };
        let draw_buf = GrowBuffer::new(
            device,
            "glyph-compose draws",
            wgpu::BufferUsages::UNIFORM,
            draw_stride * draw_initial_slots,
        );
        let draw_bind_group = draw_bind_group(device, draw_bgl, &draw_buf.buf);
        let shape_initial_cap = if primary { 64 * 1024 } else { 8 * 1024 };
        let shape_buf = GrowBuffer::new(
            device,
            "glyph-compose shapes",
            wgpu::BufferUsages::VERTEX,
            shape_initial_cap,
        );
        let cached_cell_buf = GrowBuffer::new(
            device,
            "glyph-compose cached cells",
            wgpu::BufferUsages::VERTEX,
            256,
        );
        Self {
            world_camera_buf,
            hud_camera_buf,
            field_params_buf,
            uploaded_world_cam: None,
            uploaded_hud_cam: None,
            uploaded_field_params: None,
            desktop_frame,
            gles_frame,
            ui_field,
            ui_field_gpu,
            ui_desktop_tables: supports_desktop,
            ui_item_table_cap: 1,
            uploaded_ui_items: Vec::new(),
            uploaded_ui_slots: Vec::new(),
            draw_buf,
            draw_bind_group,
            uploaded_draws: Vec::new(),
            shape_buf,
            uploaded_shapes: Vec::new(),
            cached_cell_buf,
            uploaded_cached_cells: Vec::new(),
        }
    }

    pub(super) fn buffer_bytes(&self) -> u64 {
        let ui_field_bytes: u64 = self
            .ui_field_gpu
            .storage()
            .chunks()
            .iter()
            .map(|c| c.buffer.size())
            .sum();
        let ui_desktop_table_bytes = if self.ui_desktop_tables {
            let item_bytes =
                (self.ui_item_table_cap as u64) * (std::mem::size_of::<ItemParamsGpu>() as u64);
            let override_bytes = (self.ui_field.group_overrides().len() as u64)
                * (std::mem::size_of::<u32>() as u64);
            item_bytes + override_bytes
        } else {
            0
        };
        let desktop_frame_bytes = self
            .desktop_frame
            .as_ref()
            .map_or(0, |f| f.groups_buf.cap + f.clip_boxes_buf.cap);
        let gles_frame_bytes = self.gles_frame.as_ref().map_or(0, |f| f.draw_buf.cap);
        let uniform_bytes = self.world_camera_buf.size()
            + self.hud_camera_buf.size()
            + self.field_params_buf.size();
        self.draw_buf.cap
            + self.shape_buf.cap
            + self.cached_cell_buf.cap
            + uniform_bytes
            + ui_field_bytes
            + ui_desktop_table_bytes
            + desktop_frame_bytes
            + gles_frame_bytes
    }
}

/// One world or HUD render-pass descriptor encoded by `StageCompositor::encode_pass`.
type PassDesc<'a> = (&'a str, bool, wgpu::LoadOp<wgpu::Color>, &'a [Cmd]);

/// Accumulated GPU upload byte counts across sub-batches in [`StageCompositor::render_batch`].
#[derive(Default)]
struct BatchUploadTotals {
    frame_bytes: u64,
    fills_bytes: u64,
    cached_bytes: u64,
}

/// CPU-planned state for one pass inside [`StageCompositor::render_batch`].
struct PreparedBatchPass {
    plan: Plan,
    view_proj: Mat4,
    viewport: (f32, f32),
    physical_viewport: (f32, f32),
    scale: f32,
    target_srgb: bool,
    field_targets: FieldTargets,
    clear: wgpu::Color,
    preserve_background: bool,
}

/// Desktop `@group(0)` bindings for the lazy glyph-cache bake pass.
struct DesktopBakeFrame {
    _groups_buf: wgpu::Buffer,
    _clip_boxes_buf: wgpu::Buffer,
    frame_bg: wgpu::BindGroup,
}

/// GLES 3.1 `@group(0)` bindings for the lazy glyph-cache bake pass.
struct GlesBakeFrame {
    draw_buf: GrowBuffer,
    frame_bg: wgpu::BindGroup,
}

/// One disjoint upload slot (`DerivedFieldGpu` + optional GLES dynamic uniform buffer) for a
/// `stage_glyph_bake` pass inside [`GlyphCacheGpu`].
struct GlyphBakeSlot {
    bake_field: DerivedField,
    bake_field_gpu: DerivedFieldGpu,
    desktop_tables: bool,
    item_table_cap: usize,
    gles_bake: Option<GlesBakeFrame>,
}

impl GlyphBakeSlot {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, layouts: &FieldLayouts) -> Self {
        let bake_field = DerivedField::new_empty_with_capacity(
            256,
            UI_FIELD_BLOCK_SLOTS,
            &[ItemParamsGpu::default()],
        );
        let bake_field_gpu =
            DerivedFieldGpu::new_with_layouts(device, queue, &bake_field, layouts, READBACK_WAIT);
        Self {
            bake_field,
            bake_field_gpu,
            desktop_tables: layouts.has_desktop_layouts(),
            item_table_cap: 1,
            gles_bake: None,
        }
    }

    fn buffer_bytes(&self) -> u64 {
        let slot_bytes: u64 = self
            .bake_field_gpu
            .storage()
            .chunks()
            .iter()
            .map(|c| c.buffer.size())
            .sum();
        let desktop_table_bytes = if self.desktop_tables {
            let item_bytes =
                (self.item_table_cap as u64) * (std::mem::size_of::<ItemParamsGpu>() as u64);
            let override_bytes = (self.bake_field.group_overrides().len() as u64)
                * (std::mem::size_of::<u32>() as u64);
            item_bytes + override_bytes
        } else {
            0
        };
        let gles_bytes = self.gles_bake.as_ref().map_or(0, |g| g.draw_buf.cap);
        slot_bytes + desktop_table_bytes + gles_bytes
    }
}

/// Shared GPU `R8Unorm` (or `Rgba8Unorm` fallback) coverage atlas backing
/// [`GlyphRenderMode::CachedAtlas`]. Missed monochrome outlines & sprites are baked once via the
/// unified `DerivedPipelines` (`PipeMode::Mask`) + `SharedGlyphAtlas` into this atlas; `MODE_BITMAP`
/// colour emojis and oversized glyphs bypass it directly to `DerivedField`.
struct GlyphCacheGpu {
    atlas: GlyphCacheAtlas,
    format: wgpu::TextureFormat,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    sample_bind_group: wgpu::BindGroup,
    bake_slots: [GlyphBakeSlot; GLYPH_BAKE_RING_SLOTS],
    bake_slot_cursor: usize,
    bake_camera_buf: wgpu::Buffer,
    bake_params_buf: wgpu::Buffer,
    desktop_bake: Option<DesktopBakeFrame>,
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

    fn bake_buffer_bytes(&self) -> u64 {
        let slots: u64 = self
            .bake_slots
            .iter()
            .map(GlyphBakeSlot::buffer_bytes)
            .sum();
        let desktop_bake = self
            .desktop_bake
            .as_ref()
            .map_or(0, |d| d._groups_buf.size() + d._clip_boxes_buf.size());
        slots + self.bake_camera_buf.size() + self.bake_params_buf.size() + desktop_bake
    }
}

/// Hot-reloaded override modules & pipelines for `StageShaderKind::Cells` (unified
/// `glyph_field_derived.wgsl`). `None` during normal execution so Stage shares `shared_pipelines`.
/// Keeps the canonical un-lowered WGSL source so toggling `gles_downlevel` lazily re-lowers and
/// builds matching pipelines instead of reusing a mismatched shader module.
struct CellsOverride {
    src: String,
    desktop_module: Option<wgpu::ShaderModule>,
    gles_module: Option<wgpu::ShaderModule>,
    pipelines: HashMap<FieldTargets, wgpu::RenderPipeline>,
}

fn lower_cells_src(
    src: &str,
    gles_downlevel: bool,
    footprint: Footprint,
) -> Result<String, String> {
    if gles_downlevel {
        std::panic::catch_unwind(|| glyph_field_derived::gles_source(src)).map_err(|_| {
            "glyph_field_derived.wgsl: shader cannot be lowered to GLES 3.1 (required anchors missing)"
                .to_owned()
        })
    } else if footprint == Footprint::Analytic {
        Ok(
            std::panic::catch_unwind(|| glyph_field::analytic_source(src))
                .unwrap_or_else(|_| src.to_owned()),
        )
    } else {
        Ok(src.to_owned())
    }
}

/// The coverage atlas as a plan found it: one that wraps while planning changes its epoch, and the
/// frame is planned again.
#[derive(Clone, Copy)]
pub(super) struct AtlasPass {
    pub epoch: u64,
    pub inv_size: [f32; 2],
    /// Physical pixels per logical pixel its tiles are baked for.
    pub scale: f32,
}

impl AtlasPass {
    /// `draw`, set up to sample `atlas` when there is one.
    pub fn sampled_by(atlas: Option<Self>, mut draw: DrawUniform) -> DrawUniform {
        if let Some(atlas) = atlas {
            [draw.aux[2], draw.aux[3]] = atlas.inv_size;
            draw.params[3] = atlas.scale;
        }
        draw
    }
}

/// One borrowed `UiText` run handed to [`StageCompositor::plan_ui_text_runs`].
pub(super) struct UiTextRun<'a> {
    pub text: &'a str,
    pub x: f32,
    pub y: f32,
    pub font_px: f32,
    pub color: [f32; 4],
    pub max_width: Option<f32>,
    pub z: f32,
}

pub(super) enum RegisteredViews {
    Single(wgpu::TextureView),
    Nv12 {
        y_view: wgpu::TextureView,
        uv_view: wgpu::TextureView,
        range: Nv12ColorRange,
    },
}

struct RegisteredTexture {
    views: RegisteredViews,
    encoding: TextureEncoding,
    force_opaque: bool,
    bind_group: Option<wgpu::BindGroup>,
}

impl RegisteredTexture {
    const fn is_nv12(&self) -> bool {
        matches!(self.views, RegisteredViews::Nv12 { .. })
    }
}

enum OwnedTextureBacking {
    Single {
        texture: wgpu::Texture,
        format: wgpu::TextureFormat,
    },
    Nv12 {
        y_texture: wgpu::Texture,
        uv_texture: wgpu::Texture,
    },
}

struct OwnedTexture {
    backing: OwnedTextureBacking,
    width: u32,
    height: u32,
    /// Aliases a producer's memory (`import_gpu_surface` / `import_iosurface_nv12`): never a CPU upload target.
    imported: bool,
}

impl OwnedTexture {
    fn single_texture(&self) -> Option<&wgpu::Texture> {
        match &self.backing {
            OwnedTextureBacking::Single { texture, .. } => Some(texture),
            OwnedTextureBacking::Nv12 { .. } => None,
        }
    }

    fn single_format(&self) -> Option<wgpu::TextureFormat> {
        match &self.backing {
            OwnedTextureBacking::Single { format, .. } => Some(*format),
            OwnedTextureBacking::Nv12 { .. } => None,
        }
    }

    fn is_nv12(&self) -> bool {
        matches!(self.backing, OwnedTextureBacking::Nv12 { .. })
    }

    fn byte_size(&self) -> u64 {
        match &self.backing {
            OwnedTextureBacking::Single { format, .. } => {
                let bpp = u64::from(format.block_copy_size(None).unwrap_or(4));
                u64::from(self.width) * u64::from(self.height) * bpp
            }
            OwnedTextureBacking::Nv12 { .. } => {
                let y = u64::from(self.width) * u64::from(self.height);
                let uv = u64::from(self.width / 2) * u64::from(self.height / 2) * 2;
                y + uv
            }
        }
    }
}

/// One recorded draw in a pass.
pub(super) enum Cmd {
    Shapes {
        draw: u32,
        range: Range<u32>,
    },
    /// Unified `DerivedField` UI/slab/HUD text (`draw` points to owning slab/HUD slot for dumps).
    FieldText {
        draw: u32,
        range: Range<u32>,
        /// Per-run `(gles_draw_idx, slot_range)` slices populated only in `gles_downlevel` mode.
        gles_spans: Vec<(u32, Range<u32>)>,
    },
    CellsCached {
        draw: u32,
        range: Range<u32>,
    },
    /// Per-terminal hard-rect fills (`stage_shapes.wgsl`, `SHAPE_MODE_HARD_RECT = 4.0`).
    TerminalFills {
        draw: u32,
        window: WindowId,
    },
    /// Per-terminal unified `DerivedField` ink draw (`AnalyticSlug`).
    TerminalInk {
        draw: u32,
        window: WindowId,
        gles_draw: Option<u32>,
    },
    TerminalCached {
        draw: u32,
        window: WindowId,
    },
    /// Per-terminal unified `DerivedField` overflow draw (`CachedAtlas`: emojis & >128×64 glyphs).
    TerminalOverflow {
        draw: u32,
        window: WindowId,
        gles_draw: Option<u32>,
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
pub(super) struct Plan {
    pub draws: Vec<DrawUniform>,
    pub shapes: Vec<ShapeInstance>,
    pub cached_cells: Vec<CellInstance>,
    pub field_groups: Vec<GroupRow>,
    pub field_clip_boxes: Vec<[f32; 16]>,
    pub ui_items: Vec<ItemParamsGpu>,
    pub ui_slots: Vec<DerivedSlot>,
    pub gles_draws: Vec<GlesDrawUniform>,
    pub world: Vec<Cmd>,
    pub popups: Vec<Cmd>,
    pub hud: Vec<Cmd>,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            draws: Vec::new(),
            shapes: Vec::new(),
            cached_cells: Vec::new(),
            field_groups: vec![GroupRow::default()],
            field_clip_boxes: Vec::new(),
            ui_items: Vec::new(),
            ui_slots: Vec::new(),
            gles_draws: Vec::new(),
            world: Vec::new(),
            popups: Vec::new(),
            hud: Vec::new(),
        }
    }
}

impl Plan {
    pub fn clear(&mut self) {
        self.draws.clear();
        self.shapes.clear();
        self.cached_cells.clear();
        self.field_groups.clear();
        self.field_groups.push(GroupRow::default());
        self.field_clip_boxes.clear();
        self.ui_items.clear();
        self.ui_slots.clear();
        self.gles_draws.clear();
        self.world.clear();
        self.popups.clear();
        self.hud.clear();
    }

    pub fn push_draw(&mut self, d: DrawUniform) -> u32 {
        self.draws.push(d);
        (self.draws.len() - 1) as u32
    }

    pub fn push_field_group(&mut self, group: GroupRow) -> u32 {
        let id = self.field_groups.len() as u32;
        self.field_groups.push(group);
        id
    }

    /// Push a `ClipBox` and return its 1-based `clip_box_id` (`k` -> `clip_boxes[k - 1]`).
    pub fn push_clip_box(&mut self, clip: &ClipBox) -> u32 {
        self.field_clip_boxes
            .push(clip.world_to_unit.to_cols_array());
        self.field_clip_boxes.len() as u32
    }

    pub fn push_ui_item(&mut self, item: ItemParamsGpu) -> u32 {
        let idx = self.ui_items.len() as u32;
        self.ui_items.push(item);
        idx
    }

    pub fn push_gles_draw(&mut self, u: GlesDrawUniform) -> u32 {
        let idx = self.gles_draws.len() as u32;
        self.gles_draws.push(u);
        idx
    }

    /// Record a shapes draw of whatever `fill` appends (nothing recorded when it appends nothing).
    pub fn shapes(&mut self, draw: u32, fill: impl FnOnce(&mut Vec<ShapeInstance>)) -> Option<Cmd> {
        let start = self.shapes.len() as u32;
        fill(&mut self.shapes);
        let end = self.shapes.len() as u32;
        (end > start).then_some(Cmd::Shapes {
            draw,
            range: start..end,
        })
    }

    /// Like [`Self::shapes`], recorded as a debug overlay draw.
    pub fn overlay(
        &mut self,
        draw: u32,
        fill: impl FnOnce(&mut Vec<ShapeInstance>),
    ) -> Option<Cmd> {
        self.shapes(draw, fill).map(|c| match c {
            Cmd::Shapes { draw, range } => Cmd::Overlay { draw, range },
            other => other,
        })
    }
}

pub(super) fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Build a valid 180-byte minimal OpenType/TrueType font (`head`, `hhea`, `hmtx`, `maxp`, 1 empty
/// `.notdef` glyph, `upem = 1000`, `ascender = 800`, `descender = -200`, `advance = 600`) so
/// [`StageCompositor::with_font`]`(..., None)` can initialize a valid [`SharedGlyphAtlas`] with
/// zero disk I/O even in a fontless environment.
fn minimal_empty_ttf_bytes() -> Vec<u8> {
    let mut head = [0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major=1, minor=0
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
    head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm

    let mut hhea = [0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major=1, minor=0
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascender
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descender
    hhea[34..36].copy_from_slice(&1u16.to_be_bytes()); // numberOfHMetrics

    let mut hmtx = [0u8; 4];
    hmtx[0..2].copy_from_slice(&600u16.to_be_bytes()); // advanceWidth

    let mut maxp = [0u8; 6];
    maxp[0..4].copy_from_slice(&0x0000_5000u32.to_be_bytes()); // version 0.5
    maxp[4..6].copy_from_slice(&1u16.to_be_bytes()); // numGlyphs = 1

    let tables: [(&[u8; 4], &[u8]); 4] = [
        (b"head", &head),
        (b"hhea", &hhea),
        (b"hmtx", &hmtx),
        (b"maxp", &maxp),
    ];
    let mut out = Vec::with_capacity(180);
    // Offset table: sfntVersion=1.0, numTables=4, searchRange=64, entrySelector=2, rangeShift=0.
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&4u16.to_be_bytes());
    out.extend_from_slice(&64u16.to_be_bytes());
    out.extend_from_slice(&2u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());

    let mut offset = 12u32 + 4 * 16;
    for (tag, data) in tables {
        let len = data.len() as u32;
        out.extend_from_slice(tag);
        out.extend_from_slice(&0u32.to_be_bytes()); // checksum (not checked by ttf-parser)
        out.extend_from_slice(&offset.to_be_bytes());
        out.extend_from_slice(&len.to_be_bytes());
        offset += len.div_ceil(4) * 4;
    }
    for (_, data) in tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    out
}

/// Build a zero-I/O dummy empty `FontAtlas` used only when `StageCompositor::with_font(..., None)`
/// is invoked so `shared_atlas()` always returns a valid `Arc<Mutex<SharedGlyphAtlas>>`.
fn empty_placeholder_font_atlas() -> FontAtlas {
    let spec = FontSpec::new(
        "stage-no-font",
        FontSource::bytes(minimal_empty_ttf_bytes()),
    );
    FontAtlas::load_with_initial_rows(&[spec], 1, 1)
        .expect("minimal embedded SFNT placeholder always parses")
}

/// How tall Stage lets the shared glyph atlas's curve texture grow before the atlas counts as
/// full and is rebuilt from what is on screen: 8192 rows, the height a device is asked for on
/// Vulkan and Metal, and so what the atlas could reach before it had a budget. That is 128 MiB
/// of video memory and as much of this process's, and room for some 60,000 glyphs, two thirds
/// of every glyph in every face of the bundled fonts (measured: 91,883 slots take 12,286
/// rows). A device with a lower limit of its own is full sooner.
pub const ATLAS_MAX_ROWS: u32 = 8192;

/// The least wall-clock time between two rebuilds of a full glyph atlas
/// ([`StageCompositor::rebuild_full_atlas`]): ten seconds regardless of display refresh rate or
/// output count, so a high-Hz multi-output stream cannot thrash full rebuilds every couple of
/// seconds and a slow display is not stuck waiting minutes.
pub const ATLAS_REBUILD_MIN_INTERVAL: Duration = Duration::from_secs(10);

/// An atlas found full again within this many glyph syncs of its rebuild was filled by what is
/// on screen alone (each output's frame is one sync): rebuilding it again would change
/// nothing, so nobody is asked to keep drawing for it.
const ATLAS_REFILLED_AT_ONCE_SYNCS: u32 = 4;

/// How many rebuilds in a row a host is asked to keep drawing frames for
/// ([`StageCompositor::atlas_rebuild_pending`]). A rebuild that leaves the atlas with room for
/// [`ATLAS_REBUILD_MIN_INTERVAL`] starts the count again. Past this many, something keeps
/// filling the atlas that more frames do not cure (output that never stops, a screen across
/// several outputs that cannot fit, a font that no longer loads): it is still rebuilt when
/// due, with the frames that events bring.
const ATLAS_REBUILDS_FORCED: u8 = 8;

/// Multi-output 3D `wgpu` compositor sharing one [`GpuContext`], one [`DerivedPipelines`] cache,
/// and one [`SharedGlyphAtlas`] across 1..N outputs and peer 3D hosts.
pub struct StageCompositor {
    target_format: wgpu::TextureFormat,
    footprint: Footprint,
    gles_downlevel: bool,
    textures: HashMap<u64, RegisteredTexture>,
    owned_textures: HashMap<u64, OwnedTexture>,
    theme: ThemeTokens,
    floor_grid: bool,
    floor_grid_color: [f32; 4],
    glyph_mode: GlyphRenderMode,
    text_config: TextRenderConfig,
    debug_overlay: DebugOverlayFlags,
    /// Active family metrics (`None` when constructed with `with_font(..., None)`).
    font_metrics: Option<StageFontMetrics>,
    /// Shared unified glyph pipelines (`@group(0)`/`@group(1)`/`@group(2)` + GLES downlevel).
    shared_pipelines: Arc<Mutex<DerivedPipelines>>,
    /// Shared unified GPU glyph + sparse colour-emoji atlas (`@group(1)`).
    shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
    /// High-water `font_atlas.slot_count()` recorded for `ComposeStats::glyph_texels_uploaded`.
    last_synced_slots: u32,
    /// The shared atlas had no room for the glyphs of the last frame synced
    /// ([`glyph_text::SharedGlyphAtlas::is_full`]).
    atlas_full: bool,
    /// Wall-clock timestamp of the most recent atlas reload or rebuild attempt (`None` until the
    /// first reload/rebuild so the first full-atlas rebuild is immediately due).
    last_atlas_rebuild_at: Option<Instant>,
    /// Glyph syncs completed since the atlas was last reloaded or rebuilt (saturating; starts at
    /// `u32::MAX` so the first fill never triggers [`ATLAS_REFILLED_AT_ONCE_SYNCS`]).
    syncs_since_atlas_reload: u32,
    /// The atlas was full again straight after its last rebuild
    /// ([`ATLAS_REFILLED_AT_ONCE_SYNCS`]).
    atlas_refilled_at_once: bool,
    /// Rebuilds tried since the atlas last had room for a whole wait
    /// ([`ATLAS_REBUILDS_FORCED`]; saturating).
    atlas_rebuilds_in_a_row: u8,
    /// Glyph syncs done so far ([`Self::glyph_syncs`]; wrapping).
    glyph_syncs: u64,
    /// The terminal rows cached so far may hold slots that never reached the GPU (those of
    /// the frame that filled the atlas): dropped before the next frame is planned.
    terminal_rows_stale: bool,
    /// Someone else has the shared atlas ([`Self::shared_atlas`], or it came from outside) and
    /// may hold slot numbers of it: rebuilding a full one is then theirs to do
    /// ([`Self::rebuild_full_atlas`]).
    atlas_handed_out: AtomicBool,
    draw_bgl: wgpu::BindGroupLayout,
    quad_bgl: wgpu::BindGroupLayout,
    quad_nv12_bgl: wgpu::BindGroupLayout,
    shapes_layout: wgpu::PipelineLayout,
    quad_layout: wgpu::PipelineLayout,
    quad_nv12_layout: wgpu::PipelineLayout,
    shapes_module: wgpu::ShaderModule,
    cells_cached_module: wgpu::ShaderModule,
    quad_module: wgpu::ShaderModule,
    quad_nv12_module: wgpu::ShaderModule,
    pipelines: HashMap<wgpu::TextureFormat, Pipelines>,
    /// Hot-reloaded override for `StageShaderKind::Cells` (`None` uses `shared_pipelines`).
    cells_override: Option<CellsOverride>,
    /// Persistent Vulkan pipeline cache (`None` without `PIPELINE_CACHE`, e.g. on Metal).
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipeline_cache_path: Option<PathBuf>,
    sampler: wgpu::Sampler,
    gles_draw_stride: u32,
    /// Supported texture format for the lazy `CachedAtlas` (`None` when adapter cannot back it).
    glyph_cache_format: Option<wgpu::TextureFormat>,
    /// Lazily allocated on the first frame requesting [`GlyphRenderMode::CachedAtlas`].
    glyph_cache: Option<GlyphCacheGpu>,
    draw_stride: u64,
    /// Ring of disjoint per-pass GPU upload buffer sets (starts at len 1 for single-pass
    /// `render()`; lazily grows for `render_batch()`).
    pub(super) frame_slots: Vec<FrameBuffers>,
    /// Next starting slot index in `frame_slots` (rotates across submits when `len > 1`).
    frame_slot_cursor: usize,
    terminals: HashMap<WindowId, TermCache>,
    scratch: CellScratch,
    window_batch_scratch: WindowBatchScratch,
    plan_pool: Vec<Plan>,
    draw_staging: Vec<u8>,
    gles_staging: Vec<u8>,
    render_index: u64,
    stats: ComposeStats,
    last_terminal_sync_stats: SyncStats,
    last_frame_bytes_uploaded: u64,
    last_terminal_fills_bytes_uploaded: u64,
    last_terminal_cached_bytes_uploaded: u64,
    /// Latest resolved GPU pass timings (ms) by profiler label.
    last_gpu_passes: BTreeMap<String, f64>,
    /// The last render's plan summary (its slot `Vec` reused frame to frame).
    last_dump: Option<SceneDump>,
    /// The device's DMA-BUF import table, queried on the first GPU import.
    gpu_import_caps: Option<Option<glyph_gpu::DmabufCapabilities>>,
    #[cfg(test)]
    disable_window_batching: bool,
    #[cfg(test)]
    force_single_quad_frame: bool,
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

    /// Create a compositor drawing text with `font` (`None`: no text), owning a freshly created
    /// [`DerivedPipelines`] and [`SharedGlyphAtlas`].
    #[must_use]
    pub fn with_font(
        gpu: &GpuContext,
        target_format: wgpu::TextureFormat,
        font: Option<StageFont>,
    ) -> Self {
        let shared_pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&gpu.device)));
        let (atlas, family_opt, emoji_source) = match font {
            Some(f) => {
                let (a, fam, emoji) = f.into_parts();
                (a, Some(fam), emoji)
            }
            None => (empty_placeholder_font_atlas(), None, None),
        };
        let shared_atlas = {
            let pipelines = lock_or_recover(&shared_pipelines);
            Arc::new(Mutex::new(SharedGlyphAtlas::new(
                &gpu.device,
                &gpu.queue,
                pipelines.layouts(),
                atlas,
                emoji_source,
            )))
        };
        Self::init_inner(
            gpu,
            target_format,
            shared_pipelines,
            shared_atlas,
            family_opt,
        )
    }

    /// Create a compositor wired to a host-shared [`DerivedPipelines`] and [`SharedGlyphAtlas`]
    /// with active primary `family`, so `StageApp` shares ONE atlas and ONE pipeline cache across
    /// `StageCompositor`, `WorldFieldHost`, and `Scene3DProvider`.
    #[must_use]
    pub fn with_shared_atlas(
        gpu: &GpuContext,
        target_format: wgpu::TextureFormat,
        shared_pipelines: Arc<Mutex<DerivedPipelines>>,
        shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
        family: FamilyId,
    ) -> Self {
        let mut compositor = Self::init_inner(
            gpu,
            target_format,
            shared_pipelines,
            shared_atlas,
            Some(family),
        );
        *compositor.atlas_handed_out.get_mut() = true;
        compositor
    }

    fn init_inner(
        gpu: &GpuContext,
        target_format: wgpu::TextureFormat,
        shared_pipelines: Arc<Mutex<DerivedPipelines>>,
        shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
        family_opt: Option<FamilyId>,
    ) -> Self {
        lock_or_recover(&shared_atlas).set_max_rows(ATLAS_MAX_ROWS);
        let device = &gpu.device;
        let footprint = gpu.profile.glyph_footprint();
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
        let quad_nv12_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph-compose quad nv12 bgl"),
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
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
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
        let quad_layout = layout("glyph-compose quad pl", &[Some(&draw_bgl), Some(&quad_bgl)]);
        let quad_nv12_layout = layout(
            "glyph-compose quad nv12 pl",
            &[Some(&draw_bgl), Some(&quad_nv12_bgl)],
        );
        let module = |label: &str, src: &str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };
        let shapes_module = module("stage_shapes.wgsl", STAGE_SHAPES_WGSL);
        let cells_cached_module = module("stage_cells_cached.wgsl", STAGE_CELLS_CACHED_WGSL);
        let quad_module = module("stage_quad.wgsl", STAGE_QUAD_WGSL);
        let quad_nv12_module = module("stage_quad_nv12.wgsl", STAGE_QUAD_NV12_WGSL);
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

        let (font_metrics, last_synced_slots) = {
            let shared = lock_or_recover(&shared_atlas);
            let metrics = family_opt.map(|fam| {
                StageFontMetrics::from_atlas(
                    shared.font_atlas(),
                    fam,
                    shared.emoji_source().cloned(),
                )
            });
            (metrics, shared.font_atlas().slot_count())
        };

        let min_ubo_align = device.limits().min_uniform_buffer_offset_alignment;
        let gles_draw_stride = GlesDrawUniform::aligned_stride(min_ubo_align);
        let align = u64::from(min_ubo_align).max(1);
        let draw_stride = DRAW_UNIFORM_SIZE.div_ceil(align) * align;
        let (gles_downlevel, primary_slot) = {
            let pipelines = lock_or_recover(&shared_pipelines);
            let layouts = pipelines.layouts();
            let gles_downlevel = !layouts.has_desktop_layouts();
            let slot = FrameBuffers::new(
                device,
                &gpu.queue,
                layouts,
                &draw_bgl,
                draw_stride,
                gles_draw_stride,
                gles_downlevel,
                true,
            );
            (gles_downlevel, slot)
        };
        let text_config = TextRenderConfig::default();
        // Probe capability once without allocating the coverage atlas texture or bake pipeline;
        // desktop `AnalyticSlug` sessions pay 0 MiB VRAM / 0 pipelines until a frame requests
        // `GlyphRenderMode::CachedAtlas` (see `ensure_glyph_cache`).
        let glyph_cache_format = pick_glyph_cache_format(&gpu.adapter)
            .filter(|_| device.limits().max_texture_dimension_2d >= 512);

        let mut me = Self {
            target_format,
            footprint,
            gles_downlevel,
            textures: HashMap::new(),
            owned_textures: HashMap::new(),
            theme: ThemeTokens::default(),
            floor_grid: true,
            floor_grid_color: [0.28, 0.32, 0.40, 0.5],
            glyph_mode: GlyphRenderMode::default(),
            text_config,
            debug_overlay: DebugOverlayFlags::default(),
            font_metrics,
            shared_pipelines,
            shared_atlas,
            last_synced_slots,
            atlas_full: false,
            last_atlas_rebuild_at: None,
            syncs_since_atlas_reload: u32::MAX,
            atlas_refilled_at_once: false,
            atlas_rebuilds_in_a_row: 0,
            glyph_syncs: 0,
            terminal_rows_stale: false,
            atlas_handed_out: AtomicBool::new(false),
            draw_bgl,
            quad_bgl,
            quad_nv12_bgl,
            shapes_layout,
            quad_layout,
            quad_nv12_layout,
            shapes_module,
            cells_cached_module,
            quad_module,
            quad_nv12_module,
            pipelines: HashMap::new(),
            cells_override: None,
            pipeline_cache,
            pipeline_cache_path,
            sampler,
            gles_draw_stride,
            glyph_cache_format,
            glyph_cache: None,
            draw_stride,
            frame_slots: vec![primary_slot],
            frame_slot_cursor: 0,
            terminals: HashMap::new(),
            scratch: CellScratch::default(),
            window_batch_scratch: WindowBatchScratch::default(),
            plan_pool: Vec::new(),
            draw_staging: Vec::new(),
            gles_staging: Vec::new(),
            render_index: 0,
            stats: ComposeStats::default(),
            last_terminal_sync_stats: SyncStats::default(),
            last_frame_bytes_uploaded: 0,
            last_terminal_fills_bytes_uploaded: 0,
            last_terminal_cached_bytes_uploaded: 0,
            last_gpu_passes: BTreeMap::new(),
            last_dump: None,
            gpu_import_caps: None,
            #[cfg(test)]
            disable_window_batching: false,
            #[cfg(test)]
            force_single_quad_frame: false,
        };
        me.ensure_pipelines(device, target_format);
        me.ensure_field_pipeline(
            device,
            me.scene_field_targets(target_format, FieldPipeMode::Normal),
        );
        me
    }

    /// Acquire the shared [`DerivedPipelines`] mutex (canonical lock order: always before
    /// [`Self::lock_atlas`] when both are needed).
    pub(super) fn lock_pipelines(&self) -> MutexGuard<'_, DerivedPipelines> {
        lock_or_recover(&self.shared_pipelines)
    }

    /// Acquire the shared [`SharedGlyphAtlas`] mutex.
    pub(super) fn lock_atlas(&self) -> MutexGuard<'_, SharedGlyphAtlas> {
        lock_or_recover(&self.shared_atlas)
    }

    /// The shared GPU glyph + sparse colour-emoji atlas (`@group(1)`).
    ///
    /// Whoever takes it can resolve glyphs through it and keep their slot numbers, which this
    /// compositor has no way to void. So from the first call on, a full atlas is no longer
    /// rebuilt by the compositor on its own: the caller does it, at the start of a frame
    /// ([`Self::rebuild_full_atlas`]), and has its own holders resolve again.
    #[must_use]
    pub fn shared_atlas(&self) -> &Arc<Mutex<SharedGlyphAtlas>> {
        if !self.atlas_handed_out.swap(true, Ordering::Relaxed) {
            log::info!(
                "glyph-compose: the glyph atlas was handed out; its holder rebuilds it when it \
                 fills"
            );
        }
        &self.shared_atlas
    }

    /// The shared unified glyph-field pipeline cache.
    #[must_use]
    pub fn shared_pipelines(&self) -> &Arc<Mutex<DerivedPipelines>> {
        &self.shared_pipelines
    }

    #[must_use]
    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.target_format
    }

    /// Whether the compositor is currently drawing glyphs via the GLES 3.1 zero-storage-buffer
    /// downlevel path (`vs_main_gles` / dynamic `GlesDrawUniform`).
    #[must_use]
    pub const fn is_gles_downlevel(&self) -> bool {
        self.gles_downlevel
    }

    /// Toggle the GLES 3.1 zero-storage-buffer downlevel path (forced `true` on adapters whose
    /// `max_storage_buffers_per_shader_stage < 4`; on desktop adapters this lets tests and
    /// diagnostics exercise the exact GLES 3.1 draw path). Any active hot-reloaded
    /// `glyph_field_derived.wgsl` override is re-lowered lazily on the next render for the active
    /// mode (or reverted cleanly to shared pipelines if the override cannot be lowered).
    pub fn set_gles_downlevel(&mut self, downlevel: bool) {
        let supports_desktop = self.lock_pipelines().layouts().has_desktop_layouts();
        self.gles_downlevel = downlevel || !supports_desktop;
    }

    /// Exact accumulated GPU sync stats from terminal `DerivedFieldGpu::sync_field` calls during
    /// the last render (sub-range slot bytes & 80 B item-table bytes).
    #[must_use]
    pub fn last_terminal_sync_stats(&self) -> SyncStats {
        self.last_terminal_sync_stats.clone()
    }

    /// Exact bytes uploaded via `queue.write_buffer` into per-frame compositor buffers (`draws`,
    /// `shapes`, `cached_cells`, cameras, `FieldParams`, `groups`, `clip_boxes`, `ui_field`)
    /// during the last render (`0` on unchanged idle frames).
    #[must_use]
    pub const fn last_frame_upload_bytes(&self) -> u64 {
        self.last_frame_bytes_uploaded
    }

    /// Exact bytes uploaded to terminal `fills_buf` vertex buffers during the last render (`0`
    /// when no terminal's cell fills, lines, panel, or cursor changed).
    #[must_use]
    pub const fn last_terminal_fills_upload_bytes(&self) -> u64 {
        self.last_terminal_fills_bytes_uploaded
    }

    /// Exact bytes uploaded to terminal `cached_buf` vertex buffers during the last render (sub-
    /// range row sync in `CachedAtlas`, `0` on unchanged frames and in `AnalyticSlug`).
    #[must_use]
    pub const fn last_terminal_cached_upload_bytes(&self) -> u64 {
        self.last_terminal_cached_bytes_uploaded
    }

    /// Whether a font loaded (without one, text and terminal ink are skipped).
    #[must_use]
    pub fn has_font(&self) -> bool {
        self.font_metrics.is_some()
    }

    /// Active primary [`FamilyId`], when a font is loaded.
    #[must_use]
    pub fn active_family(&self) -> Option<FamilyId> {
        self.font_metrics.as_ref().map(|m| m.family)
    }

    pub(super) const fn is_batching_disabled(&self) -> bool {
        #[cfg(test)]
        {
            self.disable_window_batching
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    pub(super) const fn is_single_quad_frame_forced(&self) -> bool {
        #[cfg(test)]
        {
            self.force_single_quad_frame
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// The compositor's active font metrics, for measuring text the same way it is drawn.
    #[must_use]
    pub fn font(&self) -> Option<&StageFontMetrics> {
        self.font_metrics.as_ref()
    }

    /// Swap the compositor's active primary font family by registered id (e.g.
    /// `"monaspace-neon"`, `"cousine"`, `"monaspace-argon"`), clearing cached terminal instances
    /// and coverage tiles so the next frame renders with the new family's glyphs and metrics.
    pub fn set_font_family(&mut self, name: &str) -> bool {
        let Some(current_family) = self.font_metrics.as_ref().map(|m| m.family) else {
            return false;
        };
        let updated = {
            let shared = self.lock_atlas();
            let atlas = shared.font_atlas();
            let Some(id) = atlas.family_id(name) else {
                return false;
            };
            if id == current_family {
                return false;
            }
            StageFontMetrics::from_atlas(atlas, id, shared.emoji_source().cloned())
        };
        self.font_metrics = Some(updated);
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

    /// Set the RGBA color used for the perspective-mode 3D floor grid.
    pub fn set_floor_grid_color(&mut self, color: [f32; 4]) {
        self.floor_grid_color = color;
    }

    /// Current RGBA color used for the perspective-mode 3D floor grid.
    #[must_use]
    pub const fn floor_grid_color(&self) -> [f32; 4] {
        self.floor_grid_color
    }

    /// Default [`GlyphRenderMode`] used when [`ComposeFrame::glyph_mode`] and
    /// [`WindowDraw::glyph_mode`](crate::WindowDraw::glyph_mode) are `None` (defaults to
    /// [`GlyphRenderMode::AnalyticSlug`]).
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
    /// Cheap no-op when unchanged. Changing `softness` updates the lazy bake uniform and
    /// invalidates cached tiles so they re-bake at the new filter width; changing `font_weight`
    /// reloads whichever active variable family is currently selected at the new `wght` axis,
    /// preserving the active family and [`glyph_text::SparseEmojiSource`] across the reload.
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
                let bake_params = glyph_bake_field_params(next.softness);
                gpu.queue
                    .write_buffer(&cache.bake_params_buf, 0, bytemuck::bytes_of(&bake_params));
                cache.atlas.clear();
            }
        }
        if weight_changed {
            self.text_config.font_weight = next.font_weight;
            self.reload_font_atlas_at(gpu, next.font_weight, Instant::now());
        }
    }

    /// Loads the active family again at `font_weight` and puts the fresh atlas in the shared
    /// one's place, keeping the family and the emoji source. Every slot number handed out
    /// before is void afterwards: this compositor forgets its own (terminal rows, the coverage
    /// cache), and the caller sees the shared atlas's generation move and has everything else
    /// that holds slots resolve again. Returns whether the atlas was replaced.
    fn reload_font_atlas_at(&mut self, gpu: &GpuContext, font_weight: f32, now: Instant) -> bool {
        let Some(active_fam) = self.font_metrics.as_ref().map(|m| m.family) else {
            return false;
        };
        let (existing_emoji, prev_family_name) = {
            let shared = self.lock_atlas();
            let name = shared
                .font_atlas()
                .family_ids()
                .into_iter()
                .find(|&id| shared.font_atlas().family_id(id) == Some(active_fam))
                .map(str::to_owned);
            (shared.emoji_source().cloned(), name)
        };
        match load_stage_font_with_family_weight_and_emoji(
            None,
            prev_family_name.as_deref(),
            font_weight,
            existing_emoji,
        ) {
            Ok(fresh) => {
                let (fresh_atlas, fresh_family, _emoji) = fresh.into_parts();
                let (new_metrics, synced_slots) = {
                    let pipelines = lock_or_recover(&self.shared_pipelines);
                    let mut shared = lock_or_recover(&self.shared_atlas);
                    shared.replace_font_atlas(
                        &gpu.device,
                        &gpu.queue,
                        pipelines.layouts(),
                        fresh_atlas,
                    );
                    let m = StageFontMetrics::from_atlas(
                        shared.font_atlas(),
                        fresh_family,
                        shared.emoji_source().cloned(),
                    );
                    (m, shared.font_atlas().slot_count())
                };
                self.last_synced_slots = synced_slots;
                self.font_metrics = Some(new_metrics);
                self.terminals.clear();
                if let Some(cache) = self.glyph_cache.as_mut() {
                    cache.atlas.clear();
                }
                self.atlas_full = false;
                self.atlas_refilled_at_once = false;
                self.terminal_rows_stale = false;
                self.syncs_since_atlas_reload = 0;
                self.last_atlas_rebuild_at = Some(now);
                true
            }
            Err(e) => {
                log::warn!(
                    "glyph-compose: font reload at wght={font_weight} failed ({e}); keeping \
                     previous font"
                );
                false
            }
        }
    }

    /// Whether at least [`ATLAS_REBUILD_MIN_INTERVAL`] has elapsed since the last atlas reload or
    /// rebuild attempt (always `true` before the first reload/rebuild).
    fn atlas_rebuild_interval_elapsed(&self, now: Instant) -> bool {
        self.last_atlas_rebuild_at
            .is_none_or(|at| now.saturating_duration_since(at) >= ATLAS_REBUILD_MIN_INTERVAL)
    }

    /// Drop terminal GPU caches that have gone undrawn for at least
    /// [`TERMINAL_CACHE_IDLE_EVICT`].
    fn evict_idle_terminals(&mut self, now: Instant) {
        self.terminals.retain(|_, t| {
            now.saturating_duration_since(t.last_used_at) < TERMINAL_CACHE_IDLE_EVICT
        });
    }

    /// What every frame does first about the glyph atlas.
    fn begin_frame_atlas(&mut self, gpu: &GpuContext, now: Instant) {
        // An atlas nobody else has is rebuilt here when it has run out of room: every slot
        // number there is belongs to this compositor, which resolves again as it plans the
        // frame. One that was handed out is its holder's to rebuild.
        if !self.atlas_handed_out.load(Ordering::Relaxed) {
            self.rebuild_full_atlas_at(gpu, now);
        }
        // The terminal rows cached before the atlas froze were encoded with slots the freeze
        // has since withdrawn.
        if std::mem::take(&mut self.terminal_rows_stale) {
            self.terminals.clear();
        }
    }

    /// Whether the shared glyph atlas has run out of room and it is time to rebuild it
    /// ([`Self::rebuild_full_atlas`] would). Costs nothing: read from what the last frame's
    /// glyph sync found.
    #[must_use]
    pub fn atlas_rebuild_due(&self) -> bool {
        self.atlas_rebuild_due_at(Instant::now())
    }

    /// Like [`Self::atlas_rebuild_due`], evaluated against `now`.
    #[must_use]
    pub fn atlas_rebuild_due_at(&self, now: Instant) -> bool {
        self.atlas_full && self.atlas_rebuild_interval_elapsed(now)
    }

    /// When a pending rebuild ([`Self::atlas_rebuild_pending`]) that is currently waiting on
    /// [`ATLAS_REBUILD_MIN_INTERVAL`] becomes due, evaluated at `now`. Returns `None` when no
    /// rebuild is pending or when it is already due.
    #[must_use]
    pub fn atlas_rebuild_deadline(&self, now: Instant) -> Option<Instant> {
        if !self.atlas_rebuild_pending() || self.atlas_rebuild_due_at(now) {
            return None;
        }
        self.last_atlas_rebuild_at
            .map(|at| at + ATLAS_REBUILD_MIN_INTERVAL)
    }

    /// How many glyph syncs this compositor has done: one for each frame of each output and
    /// for each capture. A host that asks for frames on the atlas's behalf
    /// ([`Self::atlas_rebuild_pending`]) can tell from this number whether the frames it asks
    /// for are being drawn. They are not while every output is hidden or covered.
    #[must_use]
    pub fn glyph_syncs(&self) -> u64 {
        self.glyph_syncs
    }

    /// Whether the host should keep drawing frames for the atlas's sake: it is full, so glyphs
    /// are missing from what is shown, and a rebuild will put them back once it is due
    /// ([`Self::atlas_rebuild_due`], at the start of a frame). Frames are drawn for events, and
    /// a screen that fills the atlas and then sits still would otherwise wait for one. `false`
    /// when the last rebuild was filled again at once (the screen itself does not fit), and
    /// after `ATLAS_REBUILDS_FORCED` rebuilds in a row with no room for a whole wait between
    /// them: drawing more frames for either would only burn them.
    #[must_use]
    pub fn atlas_rebuild_pending(&self) -> bool {
        self.atlas_full
            && !self.atlas_refilled_at_once
            && self.atlas_rebuilds_in_a_row < ATLAS_REBUILDS_FORCED
    }

    /// Gets the shared glyph atlas its room back when it has run out
    /// ([`glyph_text::SharedGlyphAtlas::is_full`]): loads the font again and replaces the atlas,
    /// as a font weight change does, so only what is drawn from now on takes room. Until then
    /// a full atlas draws what it already held, a cluster new to it as its first letter, and
    /// a glyph new to it not at all.
    ///
    /// Not more often than every [`ATLAS_REBUILD_MIN_INTERVAL`]: a single screen can hold more
    /// distinct clusters than the device has rows for, and rebuilding for it every frame would
    /// stall every window for nothing. Returns whether the atlas was replaced.
    ///
    /// The compositor calls this itself at the start of each frame for as long as nobody else
    /// has the atlas. A host that took it ([`Self::shared_atlas`]) calls it instead, at the
    /// start of a frame, and then does what it does after a font weight change (the shared
    /// atlas's generation has moved).
    pub fn rebuild_full_atlas(&mut self, gpu: &GpuContext) -> bool {
        self.rebuild_full_atlas_at(gpu, Instant::now())
    }

    /// Like [`Self::rebuild_full_atlas`], evaluated and timestamped at `now`.
    pub fn rebuild_full_atlas_at(&mut self, gpu: &GpuContext, now: Instant) -> bool {
        if !self.atlas_rebuild_due_at(now) {
            return false;
        }
        log::warn!(
            "glyph-compose: the glyph atlas is full; rebuilding it from the glyphs now on screen"
        );
        // Counted from this attempt even if the font does not load, so a failure is not retried
        // at every frame.
        self.syncs_since_atlas_reload = 0;
        self.last_atlas_rebuild_at = Some(now);
        self.atlas_rebuilds_in_a_row = self.atlas_rebuilds_in_a_row.saturating_add(1);
        self.reload_font_atlas_at(gpu, self.text_config.font_weight, now)
    }

    /// [`Self::rebuild_full_atlas`] without the wait between two rebuilds, for a host about to
    /// let something resolve a great many glyphs at once (a repo scene as it loads): against a
    /// full atlas it would get none of them. Returns whether the atlas was replaced.
    pub fn rebuild_full_atlas_now(&mut self, gpu: &GpuContext) -> bool {
        self.rebuild_full_atlas_now_at(gpu, Instant::now())
    }

    /// Like [`Self::rebuild_full_atlas_now`], timestamped at `now`.
    pub fn rebuild_full_atlas_now_at(&mut self, gpu: &GpuContext, now: Instant) -> bool {
        // Asked of the atlas itself: another holder's sync may have filled it since this
        // compositor last drew a frame.
        if !self.lock_atlas().is_full() {
            return false;
        }
        self.atlas_full = true;
        self.last_atlas_rebuild_at = None;
        self.rebuild_full_atlas_at(gpu, now)
    }

    /// Whether the GPU adapter supports the shared coverage cache required by
    /// [`GlyphRenderMode::CachedAtlas`].
    #[must_use]
    pub fn supports_glyph_cache(&self) -> bool {
        self.glyph_cache_format.is_some()
    }

    /// Whether the lazy [`GlyphRenderMode::CachedAtlas`] GPU texture and bake resources have been
    /// allocated yet (stays `false` in pure `AnalyticSlug` sessions).
    #[must_use]
    pub fn glyph_cache_allocated(&self) -> bool {
        self.glyph_cache.is_some()
    }

    /// Lazily allocate the shared `R8Unorm` (or `Rgba8Unorm`) glyph coverage cache on the first
    /// frame that requests [`GlyphRenderMode::CachedAtlas`].
    fn ensure_glyph_cache(&mut self, gpu: &GpuContext) {
        if self.glyph_cache.is_some() || self.glyph_cache_format.is_none() {
            return;
        }
        let cache = {
            let pipelines = lock_or_recover(&self.shared_pipelines);
            create_glyph_cache(
                gpu,
                &self.quad_bgl,
                pipelines.layouts(),
                &self.sampler,
                self.text_config.softness,
            )
        };
        self.glyph_cache = cache;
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

    /// Per-subsystem GPU allocation accounting for `ControlCommand::Inspect`.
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
    /// 1. `naga` parses and validates `src`, then checks the stage ABI (`Shapes` / `Quad`
    ///    `DrawUniform` layout, or `Cells` 3-bind-group `glyph_field_derived.wgsl` layout)
    ///    without touching the device.
    /// 2. Inside one validation/internal/OOM error scope, the module and every active pipeline
    ///    variant of that kind are rebuilt for every colour format rendered so far.
    /// 3. Zero errors: the new module and pipelines replace the old ones together. Any error:
    ///    every new object is dropped and live pipelines stay untouched.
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
        if kind == StageShaderKind::Cells {
            return self.reload_cells_shader(device, src, started);
        }
        let target_kind = PipeKind::from_stage(kind).expect("handled Cells above");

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
            for key in pipes.0.keys().filter(|k| k.kind == target_kind) {
                rebuilt.push((*format, *key, factory.build(*key, &module, *format)));
            }
        }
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
            StageShaderKind::Cells => unreachable!("handled above"),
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

    fn reload_cells_shader(
        &mut self,
        device: &wgpu::Device,
        src: &str,
        started: Instant,
    ) -> Result<ShaderReloadReport, String> {
        let effective_src = lower_cells_src(src, self.gles_downlevel, self.footprint)?;

        let formats: Vec<wgpu::TextureFormat> = self.pipelines.keys().copied().collect();
        let mut target_keys: Vec<FieldTargets> = Vec::new();
        for &format in &formats {
            target_keys.push(self.scene_field_targets(format, FieldPipeMode::Normal));
            let overdraw_key = self.scene_field_targets(format, FieldPipeMode::Overdraw);
            let need_overdraw = self.debug_overlay.overdraw
                || self
                    .cells_override
                    .as_ref()
                    .is_some_and(|o| o.pipelines.contains_key(&overdraw_key))
                || self.lock_pipelines().get_cached(overdraw_key).is_some();
            if need_overdraw {
                target_keys.push(overdraw_key);
            }
        }
        if let Some(cache) = self.glyph_cache.as_ref() {
            target_keys.push(self.bake_field_targets(cache.format));
        }

        let scope_val = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let scope_int = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let scope_oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(StageShaderKind::Cells.file_name()),
            source: wgpu::ShaderSource::Wgsl(effective_src.into()),
        });
        let factory = self.pipeline_factory(device);
        let built: HashMap<FieldTargets, wgpu::RenderPipeline> = {
            let shared = self.lock_pipelines();
            let layouts = shared.layouts();
            target_keys
                .into_iter()
                .map(|t| (t, factory.build_derived_override(layouts, &module, t)))
                .collect()
        };
        let err_oom = pollster::block_on(scope_oom.pop());
        let err_int = pollster::block_on(scope_int.pop());
        let err_val = pollster::block_on(scope_val.pop());
        if let Some(err) = err_val {
            return Err(format!(
                "{}: GPU pipeline validation failed: {err}",
                StageShaderKind::Cells.file_name()
            ));
        }
        if let Some(err) = err_int.or(err_oom) {
            return Err(format!(
                "{}: GPU pipeline build failed: {err}",
                StageShaderKind::Cells.file_name()
            ));
        }
        let compile_ms = started.elapsed().as_secs_f64() * 1000.0;
        let (desktop_module, gles_module) = if self.gles_downlevel {
            (None, Some(module))
        } else {
            (Some(module), None)
        };
        self.cells_override = Some(CellsOverride {
            src: src.to_owned(),
            desktop_module,
            gles_module,
            pipelines: built,
        });
        if let Some(cache) = self.glyph_cache.as_mut() {
            // Re-bake cached tiles against the newly reloaded glyph coverage shader.
            cache.atlas.clear();
        }
        log::info!(
            "glyph-compose: reloaded {} in {compile_ms:.1} ms across {} format(s)",
            StageShaderKind::Cells.file_name(),
            formats.len()
        );
        Ok(ShaderReloadReport {
            shader: StageShaderKind::Cells,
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
        match kind {
            StageShaderKind::Shapes => self.reload_shader(device, kind, STAGE_SHAPES_WGSL),
            StageShaderKind::Quad => self.reload_shader(device, kind, STAGE_QUAD_WGSL),
            StageShaderKind::Cells => {
                let report = self.reload_shader(device, kind, GLYPH_FIELD_DERIVED_WGSL)?;
                // Return to sharing the central `DerivedPipelines` cache after validating reset.
                self.cells_override = None;
                let formats: Vec<wgpu::TextureFormat> = self.pipelines.keys().copied().collect();
                for format in formats {
                    let normal = self.scene_field_targets(format, FieldPipeMode::Normal);
                    self.ensure_field_pipeline(device, normal);
                }
                Ok(report)
            }
        }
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
                views: RegisteredViews::Single(view),
                encoding,
                force_opaque: false,
                bind_group: None,
            },
        );
    }

    /// Register or replace a 2-plane NV12 texture (`R8Unorm` Y plane + `Rg8Unorm` UV plane)
    /// backed by external views (e.g. Vulkan `TextureAspect::Plane0`/`Plane1` views or macOS
    /// `IOSurface` plane textures) without requiring `TextureFormat::NV12`.
    pub fn register_nv12_planes(
        &mut self,
        id: u64,
        y_view: wgpu::TextureView,
        uv_view: wgpu::TextureView,
        range: Nv12ColorRange,
    ) {
        self.owned_textures.remove(&id);
        self.textures.insert(
            id,
            RegisteredTexture {
                views: RegisteredViews::Nv12 {
                    y_view,
                    uv_view,
                    range,
                },
                encoding: TextureEncoding::SrgbValues,
                force_opaque: true,
                bind_group: None,
            },
        );
    }

    /// Upload a CPU 2-plane NV12 frame (`R8Unorm` full-res luma `y_plane` + `Rg8Unorm` half-res
    /// interleaved chroma `uv_plane`) into owned GPU textures registered under `id`.
    ///
    /// Works identically on Metal and Vulkan without `TextureFormat::NV12`. Dimensions must be
    /// non-zero, even, and within the device texture limit.
    #[expect(
        clippy::too_many_arguments,
        reason = "takes explicit Y and UV plane slices, strides, dimensions, and BT.709 range"
    )]
    pub fn upload_nv12_frame(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        width: u32,
        height: u32,
        y_plane: &[u8],
        y_stride: u32,
        uv_plane: &[u8],
        uv_stride: u32,
        range: Nv12ColorRange,
    ) -> bool {
        let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
        if width < 2
            || height < 2
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || width > max_dim
            || height > max_dim
        {
            return false;
        }
        let uv_w = width / 2;
        let uv_h = height / 2;
        if y_stride < width || uv_stride < width {
            return false;
        }
        let Some(y_needed) = (y_stride as usize).checked_mul(height as usize) else {
            return false;
        };
        let Some(uv_needed) = (uv_stride as usize).checked_mul(uv_h as usize) else {
            return false;
        };
        if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
            return false;
        }

        let needs_alloc = self
            .owned_textures
            .get(&id)
            .is_none_or(|o| o.imported || !o.is_nv12() || o.width != width || o.height != height);
        if needs_alloc {
            let y_texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("glyph-compose NV12 Y plane (R8Unorm)"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let uv_texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("glyph-compose NV12 UV plane (Rg8Unorm)"),
                size: wgpu::Extent3d {
                    width: uv_w,
                    height: uv_h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
            let uv_view = uv_texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.owned_textures.insert(
                id,
                OwnedTexture {
                    backing: OwnedTextureBacking::Nv12 {
                        y_texture,
                        uv_texture,
                    },
                    width,
                    height,
                    imported: false,
                },
            );
            self.textures.insert(
                id,
                RegisteredTexture {
                    views: RegisteredViews::Nv12 {
                        y_view,
                        uv_view,
                        range,
                    },
                    encoding: TextureEncoding::SrgbValues,
                    force_opaque: true,
                    bind_group: None,
                },
            );
        } else if let Some(reg) = self.textures.get_mut(&id) {
            if let RegisteredViews::Nv12 {
                range: cur_range, ..
            } = &mut reg.views
            {
                *cur_range = range;
            }
        }

        let Some(OwnedTexture {
            backing:
                OwnedTextureBacking::Nv12 {
                    y_texture,
                    uv_texture,
                },
            ..
        }) = self.owned_textures.get(&id)
        else {
            return false;
        };
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: y_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &y_plane[..y_needed],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(y_stride),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: uv_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &uv_plane[..uv_needed],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(uv_stride),
                rows_per_image: Some(uv_h),
            },
            wgpu::Extent3d {
                width: uv_w,
                height: uv_h,
                depth_or_array_layers: 1,
            },
        );
        true
    }

    /// Import a 2-plane NV12 macOS `IOSurface` (plane 0 `R8Unorm` + plane 1 `Rg8Unorm`) zero-copy
    /// and register it under `id` for rendering via `stage_quad_nv12.wgsl`.
    pub fn import_iosurface_nv12(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        iosurface_id: u32,
        width: u32,
        height: u32,
        range: Nv12ColorRange,
    ) -> Result<(), String> {
        let imported = gpu_import::import_iosurface_nv12(gpu, iosurface_id, width, height)?;
        let y_view = imported
            .y_texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let uv_view = imported
            .uv_texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.owned_textures.insert(
            id,
            OwnedTexture {
                backing: OwnedTextureBacking::Nv12 {
                    y_texture: imported.y_texture,
                    uv_texture: imported.uv_texture,
                },
                width: imported.width,
                height: imported.height,
                imported: true,
            },
        );
        self.textures.insert(
            id,
            RegisteredTexture {
                views: RegisteredViews::Nv12 {
                    y_view,
                    uv_view,
                    range,
                },
                encoding: TextureEncoding::SrgbValues,
                force_opaque: true,
                bind_group: None,
            },
        );
        Ok(())
    }

    /// Map a [`glyph_port::PixelFormat`] + `premultiplied` flag to its `(wgpu::TextureFormat,
    /// TextureEncoding, force_opaque)` triple so full-frame and dirty-tile batch uploads share
    /// identical sRGB/linear encoding semantics.
    fn pixel_format_to_wgpu(
        pixel_format: glyph_port::PixelFormat,
        premultiplied: bool,
    ) -> (wgpu::TextureFormat, TextureEncoding, bool) {
        let force_opaque = pixel_format == glyph_port::PixelFormat::Xrgb8;
        let use_shader_premul_srgb = premultiplied && !force_opaque;
        let (format, encoding) = match (pixel_format, use_shader_premul_srgb) {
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
        (format, encoding, force_opaque)
    }

    fn upload_pixel_rect(
        gpu: &GpuContext,
        texture: &wgpu::Texture,
        rect: &glyph_port::PixelRectUpdate,
    ) {
        let needed = (rect.stride as usize) * (rect.height as usize);
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: rect.x,
                    y: rect.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &rect.data[..needed],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(rect.stride),
                rows_per_image: Some(rect.height),
            },
            wgpu::Extent3d {
                width: rect.width,
                height: rect.height,
                depth_or_array_layers: 1,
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
        let (format, encoding, force_opaque) =
            Self::pixel_format_to_wgpu(frame.format, frame.premultiplied);
        let needs_alloc = self.owned_textures.get(&id).is_none_or(|o| {
            o.imported
                || o.width != frame.width
                || o.height != frame.height
                || o.single_format() != Some(format)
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
                    backing: OwnedTextureBacking::Single { texture, format },
                    width: frame.width,
                    height: frame.height,
                    imported: false,
                },
            );
            self.textures.insert(
                id,
                RegisteredTexture {
                    views: RegisteredViews::Single(view),
                    encoding,
                    force_opaque,
                    bind_group: None,
                },
            );
        } else if let Some(reg) = self.textures.get_mut(&id) {
            reg.encoding = encoding;
            reg.force_opaque = force_opaque;
        }

        if let Some(texture) = self
            .owned_textures
            .get(&id)
            .and_then(OwnedTexture::single_texture)
        {
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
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

    /// Atomically validate and upload a [`glyph_port::PixelBatch`] (full frame or dirty-tile
    /// patch) into an owned GPU texture registered under `id`.
    ///
    /// Validates surface geometry, color space, every rectangle's bounds/stride/payload length,
    /// and (for partial patches) an existing non-imported (`!owned.imported`) backing texture of
    /// matching dimensions and encoding **before** mutating `owned_textures` or submitting any
    /// `queue.write_texture` call. All rects in a valid batch land in one GPU submission before
    /// the next render pass.
    pub fn upload_pixel_batch(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        batch: &glyph_port::PixelBatch,
    ) -> bool {
        let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
        if batch.width == 0
            || batch.height == 0
            || batch.width > max_dim
            || batch.height > max_dim
            || batch.scale_fp8 == 0
            || batch.color_space != glyph_port::ColorSpace::Srgb
            || batch.rects.is_empty()
        {
            return false;
        }

        for rect in &batch.rects {
            if rect.width == 0 || rect.height == 0 {
                return false;
            }
            if rect
                .x
                .checked_add(rect.width)
                .is_none_or(|end| end > batch.width)
                || rect
                    .y
                    .checked_add(rect.height)
                    .is_none_or(|end| end > batch.height)
            {
                return false;
            }
            let Some(min_stride) = rect.width.checked_mul(4) else {
                return false;
            };
            if rect.stride < min_stride {
                return false;
            }
            let Some(needed) = (rect.stride as usize).checked_mul(rect.height as usize) else {
                return false;
            };
            if rect.data.len() < needed {
                return false;
            }
        }
        if batch.full_frame {
            let rect_bounds: Vec<(u32, u32, u32, u32)> = batch
                .rects
                .iter()
                .map(|r| (r.x, r.y, r.width, r.height))
                .collect();
            if !glyph_port::full_frame_covers_surface(batch.width, batch.height, &rect_bounds) {
                return false;
            }
        }

        let (format, encoding, force_opaque) =
            Self::pixel_format_to_wgpu(batch.format, batch.premultiplied);

        if !batch.full_frame {
            let Some(owned) = self.owned_textures.get(&id) else {
                return false;
            };
            if owned.imported
                || owned.width != batch.width
                || owned.height != batch.height
                || owned.single_format() != Some(format)
            {
                return false;
            }
            let Some(reg) = self.textures.get(&id) else {
                return false;
            };
            if reg.is_nv12() || reg.encoding != encoding || reg.force_opaque != force_opaque {
                return false;
            }
        } else {
            let needs_alloc = self.owned_textures.get(&id).is_none_or(|o| {
                o.imported
                    || o.width != batch.width
                    || o.height != batch.height
                    || o.single_format() != Some(format)
            });
            if needs_alloc {
                let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("glyph-compose uploaded tile surface"),
                    size: wgpu::Extent3d {
                        width: batch.width,
                        height: batch.height,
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
                        backing: OwnedTextureBacking::Single { texture, format },
                        width: batch.width,
                        height: batch.height,
                        imported: false,
                    },
                );
                self.textures.insert(
                    id,
                    RegisteredTexture {
                        views: RegisteredViews::Single(view),
                        encoding,
                        force_opaque,
                        bind_group: None,
                    },
                );
            } else if let Some(reg) = self.textures.get_mut(&id) {
                reg.encoding = encoding;
                reg.force_opaque = force_opaque;
            }
        }

        let Some(texture) = self
            .owned_textures
            .get(&id)
            .and_then(OwnedTexture::single_texture)
        else {
            return false;
        };
        for rect in &batch.rects {
            Self::upload_pixel_rect(gpu, texture, rect);
        }
        true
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
                backing: OwnedTextureBacking::Single {
                    texture: imported.texture,
                    format: imported.format,
                },
                width: imported.width,
                height: imported.height,
                imported: true,
            },
        );
        self.textures.insert(
            id,
            RegisteredTexture {
                views: RegisteredViews::Single(view),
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

    /// Drop a closed window's cached GPU state (its terminal fill buffer and `DerivedFieldGpu`).
    pub fn forget_window(&mut self, id: WindowId) {
        self.terminals.remove(&id);
    }

    fn pipeline_factory<'a>(&'a self, device: &'a wgpu::Device) -> PipelineFactory<'a> {
        PipelineFactory {
            device,
            cache: self.pipeline_cache.as_ref(),
            shapes_layout: &self.shapes_layout,
            quad_layout: &self.quad_layout,
            quad_nv12_layout: &self.quad_nv12_layout,
        }
    }

    fn module(&self, kind: PipeKind) -> &wgpu::ShaderModule {
        match kind {
            PipeKind::Shapes => &self.shapes_module,
            PipeKind::Quad => &self.quad_module,
            PipeKind::QuadNv12 => &self.quad_nv12_module,
            PipeKind::CellsCached => &self.cells_cached_module,
        }
    }

    fn scene_field_targets(
        &self,
        format: wgpu::TextureFormat,
        mode: FieldPipeMode,
    ) -> FieldTargets {
        FieldTargets::scene(format, STAGE_DEPTH_FORMAT, 1, self.footprint)
            .with_mode(mode)
            .with_gles(self.gles_downlevel)
    }

    fn bake_field_targets(&self, format: wgpu::TextureFormat) -> FieldTargets {
        FieldTargets::flat(format, 1, self.footprint, FieldPipeMode::Mask)
            .with_gles(self.gles_downlevel)
    }

    fn ensure_field_pipeline(&mut self, device: &wgpu::Device, targets: FieldTargets) {
        if self.cells_override.is_some() {
            let needs_build = self
                .cells_override
                .as_ref()
                .is_some_and(|ov| !ov.pipelines.contains_key(&targets));
            if !needs_build {
                return;
            }
            let have_module = self.cells_override.as_ref().is_some_and(|ov| {
                if targets.gles_downlevel {
                    ov.gles_module.is_some()
                } else {
                    ov.desktop_module.is_some()
                }
            });
            if !have_module {
                let src = self
                    .cells_override
                    .as_ref()
                    .expect("checked above")
                    .src
                    .clone();
                match lower_cells_src(&src, targets.gles_downlevel, self.footprint) {
                    Ok(effective_src) => {
                        let scope_val = device.push_error_scope(wgpu::ErrorFilter::Validation);
                        let scope_int = device.push_error_scope(wgpu::ErrorFilter::Internal);
                        let scope_oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
                        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some(StageShaderKind::Cells.file_name()),
                            source: wgpu::ShaderSource::Wgsl(effective_src.into()),
                        });
                        let factory = PipelineFactory {
                            device,
                            cache: self.pipeline_cache.as_ref(),
                            shapes_layout: &self.shapes_layout,
                            quad_layout: &self.quad_layout,
                            quad_nv12_layout: &self.quad_nv12_layout,
                        };
                        let pipe = {
                            let shared = lock_or_recover(&self.shared_pipelines);
                            factory.build_derived_override(shared.layouts(), &module, targets)
                        };
                        let err_oom = pollster::block_on(scope_oom.pop());
                        let err_int = pollster::block_on(scope_int.pop());
                        let err_val = pollster::block_on(scope_val.pop());
                        if let Some(err) = err_val.or(err_int).or(err_oom) {
                            log::warn!(
                                "glyph-compose: hot-reloaded glyph_field_derived.wgsl failed for gles_downlevel={} ({err}); reverting to shared pipelines",
                                targets.gles_downlevel
                            );
                            self.cells_override = None;
                        } else if let Some(ov) = self.cells_override.as_mut() {
                            if targets.gles_downlevel {
                                ov.gles_module = Some(module);
                            } else {
                                ov.desktop_module = Some(module);
                            }
                            ov.pipelines.insert(targets, pipe);
                            return;
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "glyph-compose: hot-reloaded shader could not be re-lowered for gles_downlevel={} ({e}); reverting to shared pipelines",
                            targets.gles_downlevel
                        );
                        self.cells_override = None;
                    }
                }
            } else if let Some(ov) = self.cells_override.as_mut() {
                let module = if targets.gles_downlevel {
                    ov.gles_module.as_ref().expect("checked above")
                } else {
                    ov.desktop_module.as_ref().expect("checked above")
                };
                let factory = PipelineFactory {
                    device,
                    cache: self.pipeline_cache.as_ref(),
                    shapes_layout: &self.shapes_layout,
                    quad_layout: &self.quad_layout,
                    quad_nv12_layout: &self.quad_nv12_layout,
                };
                let shared = lock_or_recover(&self.shared_pipelines);
                let pipe = factory.build_derived_override(shared.layouts(), module, targets);
                ov.pipelines.insert(targets, pipe);
                return;
            }
        }
        let mut shared = lock_or_recover(&self.shared_pipelines);
        let _ = shared.pipeline(device, targets, self.pipeline_cache.as_ref());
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
        self.render_inner(gpu, target, frame, false, false, Instant::now());
    }

    #[cfg(test)]
    fn render_at(
        &mut self,
        gpu: &GpuContext,
        target: StageTarget<'_>,
        frame: &ComposeFrame<'_>,
        now: Instant,
    ) {
        self.render_inner(gpu, target, frame, false, false, now);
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
        self.render_inner(gpu, target, frame, false, true, Instant::now());
    }

    fn take_plan(&mut self) -> Plan {
        match self.plan_pool.pop() {
            Some(mut plan) => {
                plan.clear();
                plan
            }
            None => Plan::default(),
        }
    }

    fn return_plan(&mut self, mut plan: Plan) {
        if self.plan_pool.len() < MAX_BATCH_SUB_PASSES + 2 {
            plan.clear();
            self.plan_pool.push(plan);
        }
    }

    fn return_prepared_plans(&mut self, prepared: Vec<PreparedBatchPass>) {
        for item in prepared {
            self.return_plan(item.plan);
        }
    }

    /// Render multiple offscreen [`StageBatchPass`] targets in a single `CommandEncoder` +
    /// single `queue.submit()` without calling `device.poll(wait_indefinitely)` between passes.
    ///
    /// Every pass in the batch uploads into its own disjoint `FrameBuffers` slot from a
    /// lazily-allocated double-buffered ring (preventing Freedreno GLES 3.1 TBDR in-flight buffer
    /// stalls/overwrites both within a batch and across back-to-back submits), while sharing one
    /// `SharedGlyphAtlas` sync and one merged `stage_glyph_bake` pass.
    ///
    /// If a pass causes the lazy `CachedAtlas` to wrap epochs, or two passes draw the same
    /// `WindowId` terminal, `render_batch` transparently replans or splits into minimal safe
    /// sub-batches.
    pub fn render_batch(&mut self, gpu: &GpuContext, passes: &[StageBatchPass<'_>]) {
        self.render_batch_at(gpu, passes, Instant::now());
    }

    fn render_batch_at(&mut self, gpu: &GpuContext, passes: &[StageBatchPass<'_>], now: Instant) {
        if passes.is_empty() {
            return;
        }
        self.begin_frame_atlas(gpu, now);
        self.render_index += 1;
        let mut batch_stats = ComposeStats::default();
        let mut batch_sync = SyncStats::default();
        let mut batch_upload = BatchUploadTotals::default();

        let mut start = 0usize;
        let mut seen_terms: Vec<WindowId> = Vec::new();
        while start < passes.len() {
            seen_terms.clear();
            let mut end = start;
            while end < passes.len() && end - start < MAX_BATCH_SUB_PASSES {
                let conflicts = passes[end].frame.windows.iter().any(|w| {
                    matches!(w.content, crate::frame::WindowContent::Terminal { .. })
                        && seen_terms.contains(&w.id)
                });
                if conflicts && end > start {
                    break;
                }
                for w in passes[end].frame.windows {
                    if matches!(w.content, crate::frame::WindowContent::Terminal { .. })
                        && !seen_terms.contains(&w.id)
                    {
                        seen_terms.push(w.id);
                    }
                }
                end += 1;
            }
            self.render_sub_batch(
                gpu,
                &passes[start..end],
                now,
                &mut batch_stats,
                &mut batch_sync,
                &mut batch_upload,
            );
            start = end;
        }

        self.stats = batch_stats;
        self.last_terminal_sync_stats = batch_sync;
        self.last_frame_bytes_uploaded = batch_upload.frame_bytes;
        self.last_terminal_fills_bytes_uploaded = batch_upload.fills_bytes;
        self.last_terminal_cached_bytes_uploaded = batch_upload.cached_bytes;
        self.evict_idle_terminals(now);
    }

    fn ensure_frame_slots(&mut self, gpu: &GpuContext, needed: usize) {
        if self.frame_slots.len() >= needed {
            return;
        }
        let pipelines = lock_or_recover(&self.shared_pipelines);
        let layouts = pipelines.layouts();
        while self.frame_slots.len() < needed {
            self.frame_slots.push(FrameBuffers::new(
                &gpu.device,
                &gpu.queue,
                layouts,
                &self.draw_bgl,
                self.draw_stride,
                self.gles_draw_stride,
                self.gles_downlevel,
                false,
            ));
        }
    }

    fn ensure_pass_resources(
        &mut self,
        gpu: &GpuContext,
        target: &StageTarget<'_>,
        frame: &ComposeFrame<'_>,
    ) -> FieldTargets {
        let overlay = self.debug_overlay;
        let overdraw = overlay.overdraw;
        let outlines = overlay.wireframe_bounds || overlay.hit_boxes || overlay.clip_boxes;
        self.ensure_pipelines(&gpu.device, target.color_format);
        let field_mode = if overdraw {
            FieldPipeMode::Overdraw
        } else {
            FieldPipeMode::Normal
        };
        let field_targets = self.scene_field_targets(target.color_format, field_mode);
        self.ensure_field_pipeline(&gpu.device, field_targets);
        if overdraw {
            self.ensure_keys(&gpu.device, target.color_format, &OVERDRAW_SET);
        }
        if outlines {
            self.ensure_keys(&gpu.device, target.color_format, &[OVERLAY_KEY]);
        }
        if self.textures.values().any(RegisteredTexture::is_nv12) {
            self.ensure_keys(&gpu.device, target.color_format, &NV12_NORMAL_SET);
            if overdraw {
                self.ensure_keys(&gpu.device, target.color_format, &[NV12_OVERDRAW_KEY]);
            }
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
        field_targets
    }

    fn plan_batch_slice(
        &mut self,
        gpu: &GpuContext,
        sub: &[StageBatchPass<'_>],
        field_targets: &[FieldTargets],
        force_analytic: bool,
        now: Instant,
    ) -> (Vec<PreparedBatchPass>, ComposeStats, SyncStats, u64, u64) {
        let overlay = self.debug_overlay;
        let overdraw = overlay.overdraw;
        let outlines = overlay.wireframe_bounds || overlay.hit_boxes || overlay.clip_boxes;
        let mut prepared = Vec::with_capacity(sub.len());
        let mut slice_stats = ComposeStats::default();
        let mut slice_sync = SyncStats::default();
        let mut slice_fills_bytes = 0u64;
        let mut slice_cached_bytes = 0u64;

        for (pass, &ft) in sub.iter().zip(field_targets) {
            let target_srgb = pass.target.color_format.is_srgb();
            let scale = if pass.target.scale_factor > 0.0 {
                pass.target.scale_factor
            } else {
                1.0
            };
            let viewport = (
                pass.target.width as f32 / scale,
                pass.target.height as f32 / scale,
            );
            let view_proj = pass.frame.camera.view_proj(viewport);
            let mut plan = self.plan(
                gpu,
                &pass.frame,
                viewport,
                scale,
                target_srgb,
                force_analytic,
                now,
            );
            if overdraw {
                for d in &mut plan.draws {
                    d.add_flags(FLAG_DEBUG_OVERDRAW);
                }
            }
            if outlines {
                self.plan_debug_overlays(&mut plan, &pass.frame, view_proj, viewport, target_srgb);
                self.stats.draws = plan.draws.len() as u32;
                self.stats.shape_instances = plan.shapes.len() as u32;
            }
            slice_stats.accumulate(self.stats);
            slice_sync.slot_bytes_uploaded += self.last_terminal_sync_stats.slot_bytes_uploaded;
            slice_sync.item_bytes_uploaded += self.last_terminal_sync_stats.item_bytes_uploaded;
            slice_sync.override_bytes_uploaded +=
                self.last_terminal_sync_stats.override_bytes_uploaded;
            slice_fills_bytes += self.last_terminal_fills_bytes_uploaded;
            slice_cached_bytes += self.last_terminal_cached_bytes_uploaded;
            let clear = if overdraw {
                wgpu::Color::BLACK
            } else {
                clear_color(pass.frame.clear_color, target_srgb)
            };
            prepared.push(PreparedBatchPass {
                plan,
                view_proj,
                viewport,
                physical_viewport: (pass.target.width as f32, pass.target.height as f32),
                scale,
                target_srgb,
                field_targets: ft,
                clear,
                preserve_background: pass.preserve_background,
            });
        }

        (
            prepared,
            slice_stats,
            slice_sync,
            slice_fills_bytes,
            slice_cached_bytes,
        )
    }

    fn render_sub_batch(
        &mut self,
        gpu: &GpuContext,
        sub: &[StageBatchPass<'_>],
        now: Instant,
        batch_stats: &mut ComposeStats,
        batch_sync: &mut SyncStats,
        batch_upload: &mut BatchUploadTotals,
    ) {
        let field_targets: Vec<FieldTargets> = sub
            .iter()
            .map(|p| self.ensure_pass_resources(gpu, &p.target, &p.frame))
            .collect();

        let epoch0 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
        let (mut prepared, mut slice_stats, mut slice_sync, mut slice_fills, mut slice_cached) =
            self.plan_batch_slice(gpu, sub, &field_targets, false, now);
        let epoch1 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
        if epoch1 != epoch0 {
            self.return_prepared_plans(prepared);
            if let Some(cache) = self.glyph_cache.as_mut() {
                cache.atlas.clear();
            }
            let epoch2 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
            let (p2, s2, sync2, f2, c2) =
                self.plan_batch_slice(gpu, sub, &field_targets, false, now);
            let epoch3 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
            if epoch3 != epoch2 {
                self.return_prepared_plans(p2);
                if let Some(cache) = self.glyph_cache.as_mut() {
                    cache.atlas.clear();
                }
                if sub.len() > 1 {
                    // Combined batch exceeded full coverage-atlas capacity: flush each pass
                    // individually so every pass renders cleanly without dropping glyphs.
                    for i in 0..sub.len() {
                        self.render_sub_batch(
                            gpu,
                            &sub[i..=i],
                            now,
                            batch_stats,
                            batch_sync,
                            batch_upload,
                        );
                    }
                    return;
                }
                log::warn!(
                    "glyph-compose: batch pass exceeded glyph coverage atlas capacity; falling back to AnalyticSlug for this pass"
                );
                let (p3, s3, sync3, f3, c3) =
                    self.plan_batch_slice(gpu, sub, &field_targets, true, now);
                prepared = p3;
                slice_stats = s3;
                slice_sync = sync3;
                slice_fills = f3;
                slice_cached = c3;
            } else {
                prepared = p2;
                slice_stats = s2;
                slice_sync = sync2;
                slice_fills = f2;
                slice_cached = c2;
            }
        }

        batch_stats.accumulate(slice_stats);
        batch_sync.slot_bytes_uploaded += slice_sync.slot_bytes_uploaded;
        batch_sync.item_bytes_uploaded += slice_sync.item_bytes_uploaded;
        batch_sync.override_bytes_uploaded += slice_sync.override_bytes_uploaded;
        batch_upload.fills_bytes += slice_fills;
        batch_upload.cached_bytes += slice_cached;

        let added_texels = self.sync_glyphs(gpu, now);
        batch_stats.glyph_texels_uploaded = batch_stats
            .glyph_texels_uploaded
            .saturating_add(added_texels);

        // Double-buffer slots across submits so back-to-back batches never stall or overwrite
        // in-flight buffers on Freedreno GLES 3.1 TBDR.
        let need_slots = (sub.len() * 2).clamp(2, MAX_BATCH_SUB_PASSES * 2);
        self.ensure_frame_slots(gpu, need_slots);
        let ring_len = self.frame_slots.len();
        let base_slot = self.frame_slot_cursor % ring_len;
        self.frame_slot_cursor = (base_slot + sub.len()) % ring_len;

        let overdraw = self.debug_overlay.overdraw;
        for (i, item) in prepared.iter().enumerate() {
            let slot_idx = (base_slot + i) % ring_len;
            batch_upload.frame_bytes += self.upload_slot(
                gpu,
                slot_idx,
                &item.plan,
                item.view_proj,
                item.viewport,
                item.physical_viewport,
                item.scale,
                item.target_srgb,
                overdraw,
            );
            self.prepare_textures(&gpu.device, &item.plan);
        }

        let any_uses_cache = prepared.iter().any(|item| {
            !item.plan.cached_cells.is_empty()
                || item
                    .plan
                    .world
                    .iter()
                    .any(|c| matches!(c, Cmd::TerminalCached { .. }))
        });
        let cache_sync = if any_uses_cache {
            self.glyph_cache
                .as_mut()
                .map(|c| c.atlas.take_bakes())
                .filter(GlyphCacheSync::has_work)
        } else {
            None
        };
        if let Some(sync) = cache_sync.as_ref() {
            batch_stats.glyph_cache_bakes = batch_stats
                .glyph_cache_bakes
                .saturating_add(sync.bakes.len() as u32);
        }

        if let (Some(last_pass), Some(last_prepared)) = (sub.last(), prepared.last()) {
            self.stats = *batch_stats;
            self.record_scene_dump(
                &last_prepared.plan,
                &last_pass.frame,
                last_prepared.view_proj,
                [last_pass.target.width, last_pass.target.height],
            );
        }

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("glyph-compose-batch"),
            });
        let profiler = gpu.profiler.as_ref();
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

        for (i, (pass, item)) in sub.iter().zip(&prepared).enumerate() {
            let slot_idx = (base_slot + i) % ring_len;
            let first_load = if item.preserve_background && !overdraw {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(item.clear)
            };
            let render_passes: [Option<PassDesc<'_>>; 2] =
                if !item.plan.world.is_empty() || item.plan.hud.is_empty() {
                    [
                        Some(("stage_world", false, first_load, &item.plan.world)),
                        (!item.plan.hud.is_empty()).then_some((
                            "stage_hud",
                            true,
                            wgpu::LoadOp::Load,
                            &item.plan.hud,
                        )),
                    ]
                } else {
                    [Some(("stage_hud", true, first_load, &item.plan.hud)), None]
                };
            for (label, is_hud, load, cmds) in render_passes.into_iter().flatten() {
                let query = profiler.map(|p| p.borrow().begin_pass_query(label, &mut encoder));
                self.encode_pass(
                    &mut encoder,
                    slot_idx,
                    &pass.target,
                    item.field_targets,
                    label,
                    is_hud,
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
        }

        if let Some(p) = profiler {
            p.borrow_mut().resolve_queries(&mut encoder);
        }
        gpu.queue.submit(std::iter::once(encoder.finish()));
        self.return_prepared_plans(prepared);
        if profiler.is_some() {
            self.collect_gpu_timings(gpu);
        }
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
        now: Instant,
    ) {
        self.begin_frame_atlas(gpu, now);
        let saved_stats = preserve_state.then_some(self.stats);
        let saved_sync = preserve_state.then(|| self.last_terminal_sync_stats.clone());
        let saved_uploads = preserve_state.then_some((
            self.last_frame_bytes_uploaded,
            self.last_terminal_fills_bytes_uploaded,
            self.last_terminal_cached_bytes_uploaded,
        ));
        let saved_render_index = self.render_index;
        if !preserve_state {
            self.render_index += 1;
        }
        self.stats = ComposeStats::default();
        self.last_terminal_sync_stats = SyncStats::default();
        self.last_frame_bytes_uploaded = 0;
        self.last_terminal_fills_bytes_uploaded = 0;
        self.last_terminal_cached_bytes_uploaded = 0;
        let overlay = self.debug_overlay;
        let overdraw = overlay.overdraw;
        let outlines = overlay.wireframe_bounds || overlay.hit_boxes || overlay.clip_boxes;
        let field_targets = self.ensure_pass_resources(gpu, &target, frame);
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
            let p1 = self.plan(gpu, frame, viewport, scale, target_srgb, false, now);
            let epoch1 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
            if epoch1 != epoch0 {
                self.return_plan(p1);
                // Coverage atlas wrapped mid-frame: reset to empty and replan once so every window
                // and HUD layer references the same epoch.
                if let Some(cache) = self.glyph_cache.as_mut() {
                    cache.atlas.clear();
                }
                let epoch2 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
                let p2 = self.plan(gpu, frame, viewport, scale, target_srgb, false, now);
                let epoch3 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
                if epoch3 != epoch2 {
                    self.return_plan(p2);
                    // Single frame exceeded full coverage-atlas capacity: drop partial bakes and
                    // render this frame via analytic Slug so no glyph is ever lost or clipped.
                    if let Some(cache) = self.glyph_cache.as_mut() {
                        cache.atlas.clear();
                    }
                    log::warn!(
                        "glyph-compose: frame exceeded glyph coverage atlas capacity; falling back to AnalyticSlug for this frame"
                    );
                    self.plan(gpu, frame, viewport, scale, target_srgb, true, now)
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
        let _ = self.sync_glyphs(gpu, now);
        let slot_idx = self.frame_slot_cursor % self.frame_slots.len();
        if !preserve_state {
            self.frame_slot_cursor = (slot_idx + 1) % self.frame_slots.len();
        }
        self.last_frame_bytes_uploaded = self.upload_slot(
            gpu,
            slot_idx,
            &plan,
            view_proj,
            viewport,
            (target.width as f32, target.height as f32),
            scale,
            target_srgb,
            overdraw,
        );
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
        // Skip empty passes so TBDR GPUs (Adreno/Apple) never pay a redundant GMEM<->DRAM
        // load/store round-trip for a HUD-only or world-only frame; merge the colour clear into
        // `stage_hud` when `plan.world` is empty and `plan.hud` is non-empty.
        let first_load = if preserve_background && !overdraw {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(clear)
        };
        let passes: [Option<PassDesc<'_>>; 2] = if !plan.world.is_empty() || plan.hud.is_empty() {
            [
                Some(("stage_world", false, first_load, &plan.world)),
                (!plan.hud.is_empty()).then_some((
                    "stage_hud",
                    true,
                    wgpu::LoadOp::Load,
                    &plan.hud,
                )),
            ]
        } else {
            [Some(("stage_hud", true, first_load, &plan.hud)), None]
        };
        for (label, is_hud, load, cmds) in passes.into_iter().flatten() {
            let query = profiler.map(|p| p.borrow().begin_pass_query(label, &mut encoder));
            self.encode_pass(
                &mut encoder,
                slot_idx,
                &target,
                field_targets,
                label,
                is_hud,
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
        self.return_plan(plan);
        if profiler.is_some() {
            self.collect_gpu_timings(gpu);
        }

        if let Some(prev) = saved_stats {
            self.stats = prev;
            if let Some(prev_sync) = saved_sync {
                self.last_terminal_sync_stats = prev_sync;
            }
            if let Some((f, tf, tc)) = saved_uploads {
                self.last_frame_bytes_uploaded = f;
                self.last_terminal_fills_bytes_uploaded = tf;
                self.last_terminal_cached_bytes_uploaded = tc;
            }
            self.render_index = saved_render_index;
        } else {
            self.evict_idle_terminals(now);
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
            let mut next: BTreeMap<String, f64> = BTreeMap::new();
            for r in results {
                if let Some(t) = r.time {
                    *next.entry(r.label).or_default() += (t.end - t.start).max(0.0) * 1000.0;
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
        self.try_render_to_rgba_inner(
            gpu,
            width,
            height,
            1.0,
            frame,
            false,
            Instant::now(),
            |_, _, _, _, _, _| false,
        )
        .unwrap_or_else(|e| panic!("glyph-compose render_to_rgba failed: {e}"))
    }

    #[cfg(test)]
    fn render_to_rgba_at(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        frame: &ComposeFrame<'_>,
        now: Instant,
    ) -> Vec<u8> {
        self.try_render_to_rgba_inner(
            gpu,
            width,
            height,
            1.0,
            frame,
            false,
            now,
            |_, _, _, _, _, _| false,
        )
        .unwrap_or_else(|e| panic!("glyph-compose render_to_rgba_at failed: {e}"))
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
            Instant::now(),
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
        self.try_render_to_rgba_inner(
            gpu,
            width,
            height,
            scale_factor,
            frame,
            true,
            Instant::now(),
            pre_render,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal RGBA capture helper threading target dimensions, frame, state mode, timestamp, and background hook"
    )]
    fn try_render_to_rgba_inner<F>(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        scale_factor: f32,
        frame: &ComposeFrame<'_>,
        preserve_state: bool,
        now: Instant,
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
            now,
        );
        read_pixels(gpu, &color)
    }

    // ── Planning ────────────────────────────────────────────────────────────

    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-pass planner threading frame, viewport, scale, sRGB flag, analytic override, and timestamp"
    )]
    fn plan(
        &mut self,
        gpu: &GpuContext,
        frame: &ComposeFrame<'_>,
        viewport: (f32, f32),
        scale: f32,
        target_srgb: bool,
        force_analytic: bool,
        now: Instant,
    ) -> Plan {
        self.stats = ComposeStats::default();
        self.last_terminal_sync_stats = SyncStats::default();
        self.last_terminal_fills_bytes_uploaded = 0;
        self.last_terminal_cached_bytes_uploaded = 0;
        let mut plan = self.take_plan();
        let view_proj = frame.camera.view_proj(viewport);
        let atlas = self.glyph_cache.as_ref().filter(|_| !force_analytic);
        let pass = PlanPass {
            view_proj,
            viewport,
            target_srgb,
            glyph_mode: frame.glyph_mode.unwrap_or(self.glyph_mode),
            atlas: atlas.map(|c| AtlasPass {
                epoch: c.atlas.epoch(),
                inv_size: c.inv_size(),
                scale,
            }),
            now,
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
            let grid_color = self.floor_grid_color;
            if let Some(c) = plan.shapes(d, |out| {
                out.push(floor_grid(6000.0, 100.0, 2.0, grid_color));
            }) {
                plan.world.push(c);
            }
        }

        self.plan_windows(gpu, &mut plan, &pass, frame.windows);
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

        self.plan_hud_layers(&mut plan, frame.hud_layers, viewport, target_srgb, &pass);

        // Cached monochrome draws read `text_gamma` from `draw.color.x`.
        let text_params = [self.text_config.gamma, self.text_config.softness, 0.0, 0.0];
        for cmd in plan.world.iter().chain(plan.hud.iter()) {
            if let Cmd::CellsCached { draw, .. } | Cmd::TerminalCached { draw, .. } = *cmd {
                if let Some(d) = plan.draws.get_mut(draw as usize) {
                    d.color = text_params;
                }
            }
        }

        self.stats.draws = plan.draws.len() as u32;
        self.stats.shape_instances = plan.shapes.len() as u32;
        self.stats.cell_instances = (plan.ui_slots.len() + plan.cached_cells.len()) as u32;
        plan
    }

    fn plan_hud_layers(
        &mut self,
        plan: &mut Plan,
        hud_layers: &[crate::frame::HudLayerDraw<'_>],
        viewport: (f32, f32),
        target_srgb: bool,
        pass: &PlanPass,
    ) {
        if hud_layers.is_empty() {
            return;
        }
        let hud_vp = hud_view_proj(viewport);
        let hud_atlas = pass.atlas_for(pass.glyph_mode);

        // When multiple clip-free HUD layers occupy strictly disjoint screen regions (e.g. top
        // status bar + bottom dock), group all HUD shapes first and merge all HUD `FieldText` into
        // one draw call while preserving strict painter's order whenever any two layers overlap or
        // use clip-rect scroll regions.
        let can_batch_hud = !self.debug_overlay.overdraw
            && !self.is_batching_disabled()
            && hud_layers.len() >= 2
            && hud_layers.len() <= 8
            && {
                let metrics = self.font_metrics.as_ref();
                let mut bounds = [[0.0_f32; 4]; 8];
                let mut ok = true;
                for (i, layer) in hud_layers.iter().enumerate() {
                    let Some(b) = hud_layer_bounds(layer, metrics) else {
                        ok = false;
                        break;
                    };
                    if bounds[..i].iter().any(|prev| {
                        prev[0] < b[1] && b[0] < prev[1] && prev[2] < b[3] && b[2] < prev[3]
                    }) {
                        ok = false;
                        break;
                    }
                    bounds[i] = b;
                }
                ok
            };

        if can_batch_hud {
            let mut layer_draws = [0u32; 8];
            for (i, layer) in hud_layers.iter().enumerate() {
                let model = Mat4::from_translation(Vec3::new(layer.rect.x, layer.rect.y, 0.0));
                let hud = DrawUniform::new(hud_vp, model, None, 1.0, i as f32, target_srgb);
                let d = plan.push_draw(AtlasPass::sampled_by(hud_atlas, hud));
                layer_draws[i] = d;
                let shapes =
                    plan.shapes(d, |out| push_ui_rects(layer.draw_list, 0.0, 0.0, 0.0, out));
                plan.hud.extend(shapes);
            }
            if let Some(metrics) = self.font_metrics.as_ref().map(|m| m.layout_copy()) {
                let batch_field_start = plan.ui_slots.len() as u32;
                let mut batch_gles_spans = Vec::new();
                let mut first_field_draw: Option<u32> = None;
                let mut cached_cmds: [Option<Cmd>; 8] = std::array::from_fn(|_| None);
                for (i, layer) in hud_layers.iter().enumerate() {
                    let list = layer.draw_list;
                    if list.texts.is_empty() {
                        continue;
                    }
                    let hud_group_row = GroupRow::from_trs(
                        [layer.rect.x, -layer.rect.y, i as f32],
                        [0.0, 0.0, 0.0, 1.0],
                        [1.0, 1.0, 1.0],
                        [1.0, 1.0, 1.0, 1.0],
                    );
                    let hud_group_id = plan.push_field_group(hud_group_row);
                    let prev_slots = plan.ui_slots.len();
                    let prev_cached = plan.cached_cells.len() as u32;
                    self.append_ui_text_runs(
                        plan,
                        &metrics,
                        hud_group_id,
                        hud_group_row,
                        None,
                        hud_atlas,
                        list.texts.iter().map(|t| UiTextRun {
                            text: &t.text,
                            x: t.pos[0],
                            y: t.pos[1],
                            font_px: t.font_px,
                            color: t.color,
                            max_width: t.max_width,
                            z: t.z * crate::batch::z::UI_SCALE + crate::batch::z::UI_TEXT_BIAS,
                        }),
                        &mut batch_gles_spans,
                    );
                    let new_cached = plan.cached_cells.len() as u32;
                    if new_cached > prev_cached {
                        cached_cmds[i] = Some(Cmd::CellsCached {
                            draw: layer_draws[i],
                            range: prev_cached..new_cached,
                        });
                    }
                    if plan.ui_slots.len() > prev_slots {
                        first_field_draw.get_or_insert(layer_draws[i]);
                    }
                }
                for cmd in cached_cmds.into_iter().flatten() {
                    plan.hud.push(cmd);
                }
                let batch_field_end = plan.ui_slots.len() as u32;
                if batch_field_end > batch_field_start {
                    plan.hud.push(Cmd::FieldText {
                        draw: first_field_draw.unwrap_or(0),
                        range: batch_field_start..batch_field_end,
                        gles_spans: batch_gles_spans,
                    });
                }
            }
            return;
        }

        let metrics_copy = self.font_metrics.as_ref().map(|m| m.layout_copy());
        for (i, layer) in hud_layers.iter().enumerate() {
            let list = layer.draw_list;
            let model = Mat4::from_translation(Vec3::new(layer.rect.x, layer.rect.y, 0.0));
            let hud = DrawUniform::new(hud_vp, model, None, 1.0, i as f32, target_srgb);
            let d = plan.push_draw(AtlasPass::sampled_by(hud_atlas, hud));
            let shapes = plan.shapes(d, |out| push_ui_rects(list, 0.0, 0.0, 0.0, out));
            plan.hud.extend(shapes);
            if let Some(metrics) = metrics_copy.as_ref() {
                if !list.texts.is_empty() {
                    let hud_group_row = GroupRow::from_trs(
                        [layer.rect.x, -layer.rect.y, i as f32],
                        [0.0, 0.0, 0.0, 1.0],
                        [1.0, 1.0, 1.0],
                        [1.0, 1.0, 1.0, 1.0],
                    );
                    let hud_group_id = plan.push_field_group(hud_group_row);
                    let cached_start = plan.cached_cells.len() as u32;
                    let field_start = plan.ui_slots.len() as u32;
                    let mut gles_spans = Vec::new();
                    self.append_ui_text_runs(
                        plan,
                        metrics,
                        hud_group_id,
                        hud_group_row,
                        None,
                        hud_atlas,
                        list.texts.iter().map(|t| UiTextRun {
                            text: &t.text,
                            x: t.pos[0],
                            y: t.pos[1],
                            font_px: t.font_px,
                            color: t.color,
                            max_width: t.max_width,
                            z: t.z * crate::batch::z::UI_SCALE + crate::batch::z::UI_TEXT_BIAS,
                        }),
                        &mut gles_spans,
                    );
                    let cached_end = plan.cached_cells.len() as u32;
                    let field_end = plan.ui_slots.len() as u32;
                    if cached_end > cached_start {
                        plan.hud.push(Cmd::CellsCached {
                            draw: d,
                            range: cached_start..cached_end,
                        });
                    }
                    if field_end > field_start {
                        plan.hud.push(Cmd::FieldText {
                            draw: d,
                            range: field_start..field_end,
                            gles_spans,
                        });
                    }
                }
            }
            for region in &list.clips {
                let [rx, ry, rw, rh] = region.rect;
                if !rx.is_finite()
                    || !ry.is_finite()
                    || !rw.is_finite()
                    || !rh.is_finite()
                    || rw <= 0.0
                    || rh <= 0.0
                    || (region.rects.is_empty() && region.texts.is_empty())
                {
                    continue;
                }
                let cx = layer.rect.x + rx + rw * 0.5;
                let cy = layer.rect.y + ry + rh * 0.5;
                let hx = rw * 0.5;
                let hy = rh * 0.5;
                let hz = 4000.0;
                // HUD shapes and cached cells live in +Y down screen space (`hud_view_proj`).
                let clip_down = ClipBox {
                    world_to_unit: Mat4::from_scale(Vec3::new(1.0 / hx, 1.0 / hy, 1.0 / hz))
                        * Mat4::from_translation(Vec3::new(-cx, -cy, 0.0)),
                };
                let hud_clip =
                    DrawUniform::new(hud_vp, model, Some(&clip_down), 1.0, i as f32, target_srgb);
                let d_clip = plan.push_draw(AtlasPass::sampled_by(hud_atlas, hud_clip));
                if !region.rects.is_empty() {
                    let shapes = plan.shapes(d_clip, |out| {
                        out.extend(
                            region
                                .rects
                                .iter()
                                .map(|r| ShapeInstance::from_ui(r, 0.0, 0.0, 0.0)),
                        );
                    });
                    plan.hud.extend(shapes);
                }
                if let Some(metrics) = metrics_copy.as_ref() {
                    if !region.texts.is_empty() {
                        // Unified `glyph_field_derived` HUD text lives in +Y up screen space
                        // (`hud_view_proj_y_up`, with `world.y = -(layer.rect.y + local_y)`).
                        let clip_up = ClipBox {
                            world_to_unit: Mat4::from_scale(Vec3::new(
                                1.0 / hx,
                                1.0 / hy,
                                1.0 / hz,
                            )) * Mat4::from_translation(Vec3::new(-cx, cy, 0.0)),
                        };
                        let clip_id = plan.push_clip_box(&clip_up);
                        let mut hud_group_row = GroupRow::from_trs(
                            [layer.rect.x, -layer.rect.y, i as f32],
                            [0.0, 0.0, 0.0, 1.0],
                            [1.0, 1.0, 1.0],
                            [1.0, 1.0, 1.0, 1.0],
                        );
                        hud_group_row.set_clip_box_id(clip_id);
                        let hud_group_id = plan.push_field_group(hud_group_row);
                        let cached_start = plan.cached_cells.len() as u32;
                        let field_start = plan.ui_slots.len() as u32;
                        let mut gles_spans = Vec::new();
                        self.append_ui_text_runs(
                            plan,
                            metrics,
                            hud_group_id,
                            hud_group_row,
                            Some(clip_up.world_to_unit.to_cols_array()),
                            hud_atlas,
                            region.texts.iter().map(|t| UiTextRun {
                                text: &t.text,
                                x: t.pos[0],
                                y: t.pos[1],
                                font_px: t.font_px,
                                color: t.color,
                                max_width: t.max_width,
                                z: t.z * crate::batch::z::UI_SCALE + crate::batch::z::UI_TEXT_BIAS,
                            }),
                            &mut gles_spans,
                        );
                        let cached_end = plan.cached_cells.len() as u32;
                        let field_end = plan.ui_slots.len() as u32;
                        if cached_end > cached_start {
                            plan.hud.push(Cmd::CellsCached {
                                draw: d_clip,
                                range: cached_start..cached_end,
                            });
                        }
                        if field_end > field_start {
                            plan.hud.push(Cmd::FieldText {
                                draw: d_clip,
                                range: field_start..field_end,
                                gles_spans,
                            });
                        }
                    }
                }
            }
        }
    }

    /// Resolve `runs` directly into `plan.ui_slots` / `plan.cached_cells` reusing
    /// `self.scratch.text_glyphs` (zero per-run `Vec` allocations and zero `Arc` clones).
    #[expect(
        clippy::too_many_arguments,
        reason = "internal text planner threading metrics, group row, clip box, cache pass, and GLES spans"
    )]
    pub(super) fn append_ui_text_runs<'a>(
        &mut self,
        plan: &mut Plan,
        metrics: &StageFontMetrics,
        group_id: u32,
        group_row: GroupRow,
        clip_box: Option<[f32; 16]>,
        atlas_pass: Option<AtlasPass>,
        runs: impl IntoIterator<Item = UiTextRun<'a>>,
        gles_spans: &mut Vec<(u32, Range<u32>)>,
    ) {
        let mut shared = lock_or_recover(&self.shared_atlas);
        let font_atlas = shared.font_atlas_mut();
        let mut cache_atlas = match (atlas_pass, self.glyph_cache.as_mut()) {
            (Some(pass), Some(cache)) => Some((pass.scale, &mut cache.atlas)),
            _ => None,
        };
        let glyphs_scratch = &mut self.scratch.text_glyphs;
        for run in runs {
            if run.font_px <= 0.0 || run.text.is_empty() {
                continue;
            }
            let adv = metrics.advance(run.font_px);
            let mut item = ItemParamsGpu::ui_text(group_id, run.x, -run.y, run.z, run.font_px);
            item.cell_w = adv;
            let item_idx = plan.push_ui_item(item);
            let run_slot_start = plan.ui_slots.len() as u32;
            let cached_arg = cache_atlas
                .as_mut()
                .map(|(scale, ca)| (&mut **ca, *scale, &mut plan.cached_cells));
            let _ = push_text_unified_with_scratch(
                font_atlas,
                metrics,
                run.text,
                run.x,
                run.y,
                run.font_px,
                run.color,
                run.max_width,
                run.z,
                item_idx,
                &mut plan.ui_slots,
                cached_arg,
                glyphs_scratch,
            );
            let run_slot_end = plan.ui_slots.len() as u32;
            if self.gles_downlevel && run_slot_end > run_slot_start {
                let gles_idx =
                    plan.push_gles_draw(GlesDrawUniform::new(group_row, item, clip_box, group_id));
                gles_spans.push((gles_idx, run_slot_start..run_slot_end));
            }
        }
    }

    // ── GPU sync and encoding ───────────────────────────────────────────────

    /// Incrementally sync `SharedGlyphAtlas` once per submit (banded Slug curves, glyphmap, and
    /// sparse colour-emoji cells) and return newly uploaded texels (also recorded in `stats`).
    fn sync_glyphs(&mut self, gpu: &GpuContext, now: Instant) -> u64 {
        let (cur_slots, added_curves) = {
            let pipelines = lock_or_recover(&self.shared_pipelines);
            let mut shared = lock_or_recover(&self.shared_atlas);
            let prev_curves = shared.banded().curve_texel_count();
            let cur_slots = shared.font_atlas().slot_count();
            let _rebound = shared.sync(&gpu.device, &gpu.queue, pipelines.layouts());
            let new_curves = shared.banded().curve_texel_count();
            // Out of room, and frozen with it: the atlas hands out nothing new until it is
            // rebuilt (`rebuild_full_atlas`), and nothing of the frames that filled it that
            // did not fit. Rows encoded in those frames may hold such slots.
            if !self.atlas_full && self.atlas_rebuild_interval_elapsed(now) {
                self.atlas_rebuilds_in_a_row = 0;
            }
            if shared.is_full() {
                if !self.atlas_full {
                    self.atlas_refilled_at_once =
                        self.syncs_since_atlas_reload < ATLAS_REFILLED_AT_ONCE_SYNCS;
                    self.terminal_rows_stale = true;
                }
                self.atlas_full = true;
            }
            (cur_slots, new_curves.saturating_sub(prev_curves))
        };
        self.syncs_since_atlas_reload = self.syncs_since_atlas_reload.saturating_add(1);
        self.glyph_syncs = self.glyph_syncs.wrapping_add(1);
        let added_slots = cur_slots.saturating_sub(self.last_synced_slots);
        self.last_synced_slots = cur_slots;
        let uploaded = u64::from(added_slots) + u64::from(added_curves);
        self.stats.glyph_texels_uploaded = uploaded;
        uploaded
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "uploads all per-pass uniform, shape, cached-cell, and unified field buffers into one FrameBuffers slot"
    )]
    fn upload_slot(
        &mut self,
        gpu: &GpuContext,
        slot_idx: usize,
        plan: &Plan,
        world_view_proj: Mat4,
        logical_viewport: (f32, f32),
        physical_viewport: (f32, f32),
        scale: f32,
        target_srgb: bool,
        overdraw: bool,
    ) -> u64 {
        let device = &gpu.device;
        let queue = &gpu.queue;
        let draw_stride = self.draw_stride as usize;
        let gles_downlevel = self.gles_downlevel;
        let gles_draw_stride = self.gles_draw_stride;
        let text_gamma = self.text_config.gamma;
        let text_softness = self.text_config.softness;
        let draw_bgl = &self.draw_bgl;
        let shared_pipelines = &self.shared_pipelines;
        let draw_staging = &mut self.draw_staging;
        let gles_staging = &mut self.gles_staging;
        let slot = &mut self.frame_slots[slot_idx];
        let mut uploaded_bytes = 0u64;

        let draw_bytes_len = plan.draws.len().max(1) * draw_stride;
        draw_staging.clear();
        draw_staging.resize(draw_bytes_len, 0);
        for (i, d) in plan.draws.iter().enumerate() {
            draw_staging[i * draw_stride..i * draw_stride + DRAW_UNIFORM_SIZE as usize]
                .copy_from_slice(bytemuck::bytes_of(d));
        }
        if sync_grow_buf(
            &mut slot.draw_buf,
            &mut slot.uploaded_draws,
            device,
            queue,
            draw_staging,
            &mut uploaded_bytes,
        ) {
            slot.draw_bind_group = draw_bind_group(device, draw_bgl, &slot.draw_buf.buf);
        }
        let _ = sync_grow_buf(
            &mut slot.shape_buf,
            &mut slot.uploaded_shapes,
            device,
            queue,
            bytemuck::cast_slice(&plan.shapes),
            &mut uploaded_bytes,
        );
        if !plan.cached_cells.is_empty() {
            let _ = sync_grow_buf(
                &mut slot.cached_cell_buf,
                &mut slot.uploaded_cached_cells,
                device,
                queue,
                bytemuck::cast_slice(&plan.cached_cells),
                &mut uploaded_bytes,
            );
        }

        // Unified `DerivedField` per-pass cameras & params.
        let world_cam =
            FieldCameraUniform::new(world_view_proj, Vec3::ZERO, physical_viewport, scale);
        let hud_cam = FieldCameraUniform::new(
            hud_view_proj_y_up(logical_viewport),
            Vec3::ZERO,
            physical_viewport,
            scale,
        );
        let mut field_params = FieldParams::stage(
            plan.field_groups.len() as u32,
            target_srgb,
            text_gamma,
            text_softness,
        );
        if overdraw {
            field_params.flags |= FIELD_FLAG_DEBUG_OVERDRAW;
        }
        sync_fixed_uniform(
            &slot.world_camera_buf,
            &mut slot.uploaded_world_cam,
            queue,
            bytemuck::bytes_of(&world_cam),
            &mut uploaded_bytes,
        );
        sync_fixed_uniform(
            &slot.hud_camera_buf,
            &mut slot.uploaded_hud_cam,
            queue,
            bytemuck::bytes_of(&hud_cam),
            &mut uploaded_bytes,
        );
        sync_fixed_uniform(
            &slot.field_params_buf,
            &mut slot.uploaded_field_params,
            queue,
            bytemuck::bytes_of(&field_params),
            &mut uploaded_bytes,
        );

        if gles_downlevel {
            if slot.gles_frame.is_none() {
                let gf = {
                    let pipelines = lock_or_recover(shared_pipelines);
                    create_gles_field_frame(
                        device,
                        pipelines.layouts(),
                        &slot.world_camera_buf,
                        &slot.hud_camera_buf,
                        &slot.field_params_buf,
                        gles_draw_stride,
                    )
                };
                slot.gles_frame = Some(gf);
            }
            let gstride = gles_draw_stride as usize;
            let gbytes_len = plan.gles_draws.len().max(1) * gstride;
            gles_staging.clear();
            gles_staging.resize(gbytes_len, 0);
            for (i, u) in plan.gles_draws.iter().enumerate() {
                gles_staging[i * gstride..i * gstride + std::mem::size_of::<GlesDrawUniform>()]
                    .copy_from_slice(bytemuck::bytes_of(u));
            }
            if let Some(gf) = slot.gles_frame.as_mut() {
                if sync_grow_buf(
                    &mut gf.draw_buf,
                    &mut gf.uploaded_draws,
                    device,
                    queue,
                    gles_staging,
                    &mut uploaded_bytes,
                ) {
                    let pipelines = lock_or_recover(shared_pipelines);
                    let layouts = pipelines.layouts();
                    gf.world_frame_bg = layouts.create_gles_frame_bind_group(
                        device,
                        "glyph-compose gles world field bg (g0)",
                        &GlesFrameResources {
                            camera: &slot.world_camera_buf,
                            params: &slot.field_params_buf,
                            draw_uniform: &gf.draw_buf.buf,
                        },
                    );
                    gf.hud_frame_bg = layouts.create_gles_frame_bind_group(
                        device,
                        "glyph-compose gles hud field bg (g0)",
                        &GlesFrameResources {
                            camera: &slot.hud_camera_buf,
                            params: &slot.field_params_buf,
                            draw_uniform: &gf.draw_buf.buf,
                        },
                    );
                }
            }
        } else if let Some(df) = slot.desktop_frame.as_mut() {
            let grew_groups = sync_grow_buf(
                &mut df.groups_buf,
                &mut df.uploaded_groups,
                device,
                queue,
                bytemuck::cast_slice(&plan.field_groups),
                &mut uploaded_bytes,
            );
            let identity_clip = [Mat4::IDENTITY.to_cols_array()];
            let clip_slice: &[[f32; 16]] = if plan.field_clip_boxes.is_empty() {
                &identity_clip
            } else {
                &plan.field_clip_boxes
            };
            let grew_clips = sync_grow_buf(
                &mut df.clip_boxes_buf,
                &mut df.uploaded_clip_boxes,
                device,
                queue,
                bytemuck::cast_slice(clip_slice),
                &mut uploaded_bytes,
            );
            if grew_groups || grew_clips {
                let pipelines = lock_or_recover(shared_pipelines);
                let layouts = pipelines.layouts();
                df.world_frame_bg = layouts.create_frame_bind_group(
                    device,
                    "glyph-compose world field bg (g0)",
                    &FieldFrameResources {
                        camera: &slot.world_camera_buf,
                        params: &slot.field_params_buf,
                        groups: &df.groups_buf.buf,
                        clip_boxes: &df.clip_boxes_buf.buf,
                    },
                );
                df.hud_frame_bg = layouts.create_frame_bind_group(
                    device,
                    "glyph-compose hud field bg (g0)",
                    &FieldFrameResources {
                        camera: &slot.hud_camera_buf,
                        params: &slot.field_params_buf,
                        groups: &df.groups_buf.buf,
                        clip_boxes: &df.clip_boxes_buf.buf,
                    },
                );
            }
        }

        if !plan.ui_slots.is_empty() {
            let items_bytes: &[u8] = bytemuck::cast_slice(&plan.ui_items);
            let slots_bytes: &[u8] = bytemuck::cast_slice(&plan.ui_slots);
            let items_changed = slot.uploaded_ui_items.as_slice() != items_bytes;
            let slots_changed = slot.uploaded_ui_slots.as_slice() != slots_bytes;
            if items_changed {
                slot.ui_field.set_items(&plan.ui_items);
                if plan.ui_items.len() > slot.ui_item_table_cap {
                    slot.ui_item_table_cap = plan.ui_items.len().next_power_of_two();
                }
                slot.uploaded_ui_items.clear();
                slot.uploaded_ui_items.extend_from_slice(items_bytes);
            }
            if slots_changed {
                slot.ui_field.resize(plan.ui_slots.len());
                slot.ui_field.write_slots_slice(0, &plan.ui_slots);
                slot.uploaded_ui_slots.clear();
                slot.uploaded_ui_slots.extend_from_slice(slots_bytes);
            }
            if items_changed || slots_changed {
                let sync = slot.ui_field_gpu.sync_field(device, queue, &slot.ui_field);
                uploaded_bytes += sync.slot_bytes_uploaded
                    + sync.item_bytes_uploaded
                    + sync.override_bytes_uploaded;
            }
        }

        uploaded_bytes
    }

    fn encode_glyph_bake_pass(
        &mut self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        sync: &GlyphCacheSync,
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        let Some(cache_format) = self.glyph_cache.as_ref().map(|c| c.format) else {
            return;
        };
        let bake_targets = self.bake_field_targets(cache_format);
        self.ensure_field_pipeline(&gpu.device, bake_targets);

        let mut gles_runs: Vec<(GlesDrawUniform, Range<u32>)> = Vec::new();
        let slot_count: u32;
        let bake_slot_idx: usize;
        {
            let cache = self.glyph_cache.as_mut().expect("checked");
            if !sync.bakes.is_empty() {
                bake_slot_idx = cache.bake_slot_cursor % GLYPH_BAKE_RING_SLOTS;
                cache.bake_slot_cursor = (bake_slot_idx + 1) % GLYPH_BAKE_RING_SLOTS;
                let mut sorted: Vec<&PendingGlyphBake> = sync.bakes.iter().collect();
                sorted.sort_unstable_by_key(|b| (b.entry.y, b.entry.width_px, b.entry.height_px));

                let mut items: Vec<ItemParamsGpu> = Vec::new();
                let mut slots: Vec<DerivedSlot> = Vec::with_capacity(sorted.len());
                let mut cur_key: Option<(u16, u16, u16)> = None;
                let mut cur_item_idx = 0u32;
                let mut cur_start = 0u32;
                let identity_group = GroupRow::default();

                for bake in &sorted {
                    let key = (bake.entry.y, bake.entry.width_px, bake.entry.height_px);
                    if cur_key != Some(key) {
                        if cur_key.is_some() {
                            let end = slots.len() as u32;
                            if self.gles_downlevel && end > cur_start {
                                gles_runs.push((
                                    GlesDrawUniform::new(
                                        identity_group,
                                        items[cur_item_idx as usize],
                                        None,
                                        0,
                                    ),
                                    cur_start..end,
                                ));
                            }
                        }
                        cur_key = Some(key);
                        cur_item_idx = items.len() as u32;
                        cur_start = slots.len() as u32;
                        items.push(ItemParamsGpu::terminal(
                            0,
                            0.0,
                            -f32::from(bake.entry.y),
                            0.0,
                            f32::from(bake.entry.width_px),
                            f32::from(bake.entry.height_px),
                            f32::from(bake.entry.height_px),
                            0.0,
                        ));
                    }
                    slots.push(DerivedSlot::cell(
                        f32::from(bake.entry.x),
                        0,
                        bake.key.slot,
                        1,
                        0xFFFF_FFFF,
                        cur_item_idx,
                    ));
                }
                if cur_key.is_some() {
                    let end = slots.len() as u32;
                    if self.gles_downlevel && end > cur_start {
                        gles_runs.push((
                            GlesDrawUniform::new(
                                identity_group,
                                items[cur_item_idx as usize],
                                None,
                                0,
                            ),
                            cur_start..end,
                        ));
                    }
                }

                slot_count = slots.len() as u32;
                let bake_slot = &mut cache.bake_slots[bake_slot_idx];
                bake_slot.bake_field.set_items(&items);
                if items.len() > bake_slot.item_table_cap {
                    bake_slot.item_table_cap = items.len().next_power_of_two();
                }
                bake_slot.bake_field.resize(slots.len());
                bake_slot.bake_field.write_slots_slice(0, &slots);
                let _ = bake_slot.bake_field_gpu.sync_field(
                    &gpu.device,
                    &gpu.queue,
                    &bake_slot.bake_field,
                );

                if self.gles_downlevel {
                    if bake_slot.gles_bake.is_none() {
                        let pipelines = lock_or_recover(&self.shared_pipelines);
                        bake_slot.gles_bake = Some(create_gles_bake_frame(
                            &gpu.device,
                            pipelines.layouts(),
                            &cache.bake_camera_buf,
                            &cache.bake_params_buf,
                            self.gles_draw_stride,
                        ));
                    }
                    let gstride = self.gles_draw_stride as usize;
                    let gbytes_len = gles_runs.len().max(1) * gstride;
                    self.gles_staging.clear();
                    self.gles_staging.resize(gbytes_len, 0);
                    for (i, (u, _)) in gles_runs.iter().enumerate() {
                        self.gles_staging
                            [i * gstride..i * gstride + std::mem::size_of::<GlesDrawUniform>()]
                            .copy_from_slice(bytemuck::bytes_of(u));
                    }
                    if let Some(gb) = bake_slot.gles_bake.as_mut() {
                        if gb
                            .draw_buf
                            .write(&gpu.device, &gpu.queue, &self.gles_staging)
                        {
                            let pipelines = lock_or_recover(&self.shared_pipelines);
                            gb.frame_bg = pipelines.layouts().create_gles_frame_bind_group(
                                &gpu.device,
                                "glyph-compose gles glyph bake bg (g0)",
                                &GlesFrameResources {
                                    camera: &cache.bake_camera_buf,
                                    params: &cache.bake_params_buf,
                                    draw_uniform: &gb.draw_buf.buf,
                                },
                            );
                        }
                    }
                }
            } else {
                bake_slot_idx = 0;
                slot_count = 0;
            }
        }

        let cache = self.glyph_cache.as_ref().expect("checked");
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
        if slot_count > 0 {
            let bake_slot = &cache.bake_slots[bake_slot_idx];
            let shared_pipes = self.lock_pipelines();
            let shared_atlas = self.lock_atlas();
            let bake_pipe = self
                .cells_override
                .as_ref()
                .and_then(|o| o.pipelines.get(&bake_targets))
                .or_else(|| shared_pipes.get_cached(bake_targets))
                .expect("bake pipeline ensured above");
            pass.set_pipeline(bake_pipe);
            pass.set_bind_group(GROUP_ATLAS, shared_atlas.bind_group(), &[]);
            let chunk_cap = bake_slot.bake_field.chunk_capacity().max(1);
            let mut chunk_draws: Vec<(u32, Range<u32>)> = Vec::with_capacity(4);
            if self.gles_downlevel {
                let gb = bake_slot
                    .gles_bake
                    .as_ref()
                    .expect("gles bake frame initialized above");
                for (idx, (_, range)) in gles_runs.iter().enumerate() {
                    let offset = (idx as u32) * self.gles_draw_stride;
                    pass.set_bind_group(GROUP_FRAME, &gb.frame_bg, &[offset]);
                    chunk_draws.clear();
                    for (c, r, _) in split_at_chunks(range.start, range.len() as u32, chunk_cap) {
                        chunk_draws.push((c, r));
                    }
                    bake_slot
                        .bake_field_gpu
                        .record_draws_gles(&mut pass, &chunk_draws);
                }
            } else {
                let db = cache
                    .desktop_bake
                    .as_ref()
                    .expect("desktop bake frame initialized");
                pass.set_bind_group(GROUP_FRAME, &db.frame_bg, &[]);
                for (c, r, _) in split_at_chunks(0, slot_count, chunk_cap) {
                    chunk_draws.push((c, r));
                }
                bake_slot
                    .bake_field_gpu
                    .record_draws(&mut pass, &chunk_draws);
            }
        }
    }

    fn prepare_textures(&mut self, device: &wgpu::Device, plan: &Plan) {
        for cmd in &plan.world {
            if let Cmd::Quad { texture, .. } | Cmd::PopupQuad { texture, .. } = cmd {
                if let Some(t) = self.textures.get_mut(texture) {
                    if t.bind_group.is_none() {
                        t.bind_group = Some(match &t.views {
                            RegisteredViews::Single(view) => {
                                device.create_bind_group(&wgpu::BindGroupDescriptor {
                                    label: Some("glyph-compose slab texture bg"),
                                    layout: &self.quad_bgl,
                                    entries: &[
                                        wgpu::BindGroupEntry {
                                            binding: 0,
                                            resource: wgpu::BindingResource::TextureView(view),
                                        },
                                        wgpu::BindGroupEntry {
                                            binding: 1,
                                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                                        },
                                    ],
                                })
                            }
                            RegisteredViews::Nv12 {
                                y_view, uv_view, ..
                            } => device.create_bind_group(&wgpu::BindGroupDescriptor {
                                label: Some("glyph-compose slab nv12 texture bg"),
                                layout: &self.quad_nv12_bgl,
                                entries: &[
                                    wgpu::BindGroupEntry {
                                        binding: 0,
                                        resource: wgpu::BindingResource::TextureView(y_view),
                                    },
                                    wgpu::BindGroupEntry {
                                        binding: 1,
                                        resource: wgpu::BindingResource::TextureView(uv_view),
                                    },
                                    wgpu::BindGroupEntry {
                                        binding: 2,
                                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                                    },
                                ],
                            }),
                        });
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "render pass encoder threading slot index, target, unified field target key, pass kind, load op, and timestamps"
    )]
    fn encode_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        slot_idx: usize,
        target: &StageTarget<'_>,
        field_targets: FieldTargets,
        label: &str,
        is_hud: bool,
        color_load: wgpu::LoadOp<wgpu::Color>,
        cmds: &[Cmd],
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        let slot = &self.frame_slots[slot_idx];
        let pipes = &self.pipelines[&target.color_format];
        let (mode, popup_mode) = if self.debug_overlay.overdraw {
            (PipeMode::Overdraw, PipeMode::Overdraw)
        } else {
            (PipeMode::Normal, PipeMode::NoDepthWrite)
        };
        let shapes_pipe = pipes.get(PipeKind::Shapes, mode);
        let cells_cached_pipe = pipes.0.get(&PipeKey::new(PipeKind::CellsCached, mode));
        let quad_pipe = pipes.get(PipeKind::Quad, mode);
        let popup_pipe = pipes.get(PipeKind::Quad, popup_mode);
        let quad_nv12_pipe = pipes.0.get(&PipeKey::new(PipeKind::QuadNv12, mode));
        let popup_nv12_pipe = pipes.0.get(&PipeKey::new(PipeKind::QuadNv12, popup_mode));
        let overlay_pipe = pipes.0.get(&OVERLAY_KEY);

        let shared_pipes = self.lock_pipelines();
        let shared_atlas = self.lock_atlas();
        let field_pipe = self
            .cells_override
            .as_ref()
            .and_then(|o| o.pipelines.get(&field_targets))
            .or_else(|| shared_pipes.get_cached(field_targets))
            .expect("unified glyph field pipeline ensured before encode_pass");
        let atlas_bg = shared_atlas.bind_group();
        let desktop_field_bg = slot.desktop_frame.as_ref().map(|df| {
            if is_hud {
                &df.hud_frame_bg
            } else {
                &df.world_frame_bg
            }
        });
        let gles_field_bg = slot.gles_frame.as_ref().map(|gf| {
            if is_hud {
                &gf.hud_frame_bg
            } else {
                &gf.world_frame_bg
            }
        });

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
        let ui_chunk_cap = slot.ui_field.chunk_capacity().max(1);
        let mut chunk_draws = ChunkDrawBuf::new();

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ActivePipe {
            Shapes,
            Field,
            CellsCached,
            Quad,
            PopupQuad,
            QuadNv12,
            PopupQuadNv12,
            Overlay,
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ActiveG0 {
            None,
            Draw(u32),
            FieldDesktop,
            FieldGles(u32),
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ActiveG1 {
            None,
            Atlas,
            GlyphCache,
            Texture(u64),
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ActiveVb0 {
            None,
            Shapes,
            CachedCells,
            TerminalFills(WindowId),
            TerminalCached(WindowId),
        }

        let mut active_pipe: Option<ActivePipe> = None;
        let mut active_g0 = ActiveG0::None;
        let mut active_g1 = ActiveG1::None;
        let mut active_vb0 = ActiveVb0::None;

        macro_rules! bind_pipe {
            ($kind:expr, $pipe:expr) => {
                if active_pipe != Some($kind) {
                    let was_field = active_pipe == Some(ActivePipe::Field);
                    let now_field = $kind == ActivePipe::Field;
                    pass.set_pipeline($pipe);
                    active_pipe = Some($kind);
                    if was_field != now_field {
                        active_g0 = ActiveG0::None;
                        active_g1 = ActiveG1::None;
                    } else if matches!($kind, ActivePipe::Shapes | ActivePipe::Overlay) {
                        active_g1 = ActiveG1::None;
                    }
                }
            };
        }

        for cmd in cmds {
            match cmd {
                Cmd::Shapes { draw, range } => {
                    bind_pipe!(ActivePipe::Shapes, shapes_pipe);
                    let off = offset(*draw);
                    if active_g0 != ActiveG0::Draw(off) {
                        pass.set_bind_group(0, &slot.draw_bind_group, &[off]);
                        active_g0 = ActiveG0::Draw(off);
                    }
                    if active_vb0 != ActiveVb0::Shapes {
                        pass.set_vertex_buffer(0, slot.shape_buf.buf.slice(..));
                        active_vb0 = ActiveVb0::Shapes;
                    }
                    pass.draw(0..6, range.clone());
                }
                Cmd::FieldText {
                    range, gles_spans, ..
                } => {
                    if range.is_empty() {
                        continue;
                    }
                    bind_pipe!(ActivePipe::Field, field_pipe);
                    if active_g1 != ActiveG1::Atlas {
                        pass.set_bind_group(GROUP_ATLAS, atlas_bg, &[]);
                        active_g1 = ActiveG1::Atlas;
                    }
                    if self.gles_downlevel {
                        let Some(gbg) = gles_field_bg else {
                            continue;
                        };
                        for (gles_idx, run_range) in gles_spans {
                            let goff = (*gles_idx) * self.gles_draw_stride;
                            if active_g0 != ActiveG0::FieldGles(goff) {
                                pass.set_bind_group(GROUP_FRAME, gbg, &[goff]);
                                active_g0 = ActiveG0::FieldGles(goff);
                            }
                            chunk_draws.clear();
                            for (c, r, _) in split_at_chunks(
                                run_range.start,
                                run_range.len() as u32,
                                ui_chunk_cap,
                            ) {
                                chunk_draws.push((c, r));
                            }
                            slot.ui_field_gpu
                                .record_draws_gles(&mut pass, chunk_draws.as_slice());
                            active_vb0 = ActiveVb0::None;
                        }
                    } else {
                        let Some(dbg) = desktop_field_bg else {
                            continue;
                        };
                        if active_g0 != ActiveG0::FieldDesktop {
                            pass.set_bind_group(GROUP_FRAME, dbg, &[]);
                            active_g0 = ActiveG0::FieldDesktop;
                        }
                        chunk_draws.clear();
                        for (c, r, _) in
                            split_at_chunks(range.start, range.len() as u32, ui_chunk_cap)
                        {
                            chunk_draws.push((c, r));
                        }
                        slot.ui_field_gpu
                            .record_draws(&mut pass, chunk_draws.as_slice());
                    }
                }
                Cmd::CellsCached { draw, range } => {
                    let (Some(cache), Some(pipe)) = (self.glyph_cache.as_ref(), cells_cached_pipe)
                    else {
                        continue;
                    };
                    bind_pipe!(ActivePipe::CellsCached, pipe);
                    let off = offset(*draw);
                    if active_g0 != ActiveG0::Draw(off) {
                        pass.set_bind_group(0, &slot.draw_bind_group, &[off]);
                        active_g0 = ActiveG0::Draw(off);
                    }
                    if active_g1 != ActiveG1::GlyphCache {
                        pass.set_bind_group(1, &cache.sample_bind_group, &[]);
                        active_g1 = ActiveG1::GlyphCache;
                    }
                    if active_vb0 != ActiveVb0::CachedCells {
                        pass.set_vertex_buffer(0, slot.cached_cell_buf.buf.slice(..));
                        active_vb0 = ActiveVb0::CachedCells;
                    }
                    pass.draw(0..6, range.clone());
                }
                Cmd::TerminalFills { draw, window } => {
                    let Some(t) = self.terminals.get(window) else {
                        continue;
                    };
                    if t.fills_count == 0 {
                        continue;
                    }
                    bind_pipe!(ActivePipe::Shapes, shapes_pipe);
                    let off = offset(*draw);
                    if active_g0 != ActiveG0::Draw(off) {
                        pass.set_bind_group(0, &slot.draw_bind_group, &[off]);
                        active_g0 = ActiveG0::Draw(off);
                    }
                    if active_vb0 != ActiveVb0::TerminalFills(*window) {
                        pass.set_vertex_buffer(0, t.fills_buf.buf.slice(..));
                        active_vb0 = ActiveVb0::TerminalFills(*window);
                    }
                    pass.draw(0..6, 0..t.fills_count);
                }
                Cmd::TerminalInk {
                    window, gles_draw, ..
                }
                | Cmd::TerminalOverflow {
                    window, gles_draw, ..
                } => {
                    let Some(t) = self.terminals.get(window) else {
                        continue;
                    };
                    if t.grid_slots == 0 {
                        continue;
                    }
                    chunk_draws.clear();
                    let chunk_cap = t.field.chunk_capacity().max(1);
                    for (c, r, _) in split_at_chunks(0, t.grid_slots, chunk_cap) {
                        chunk_draws.push((c, r));
                    }
                    if chunk_draws.is_empty() {
                        continue;
                    }
                    bind_pipe!(ActivePipe::Field, field_pipe);
                    if active_g1 != ActiveG1::Atlas {
                        pass.set_bind_group(GROUP_ATLAS, atlas_bg, &[]);
                        active_g1 = ActiveG1::Atlas;
                    }
                    if self.gles_downlevel {
                        let (Some(gbg), Some(gles_idx)) = (gles_field_bg, *gles_draw) else {
                            continue;
                        };
                        let goff = gles_idx * self.gles_draw_stride;
                        if active_g0 != ActiveG0::FieldGles(goff) {
                            pass.set_bind_group(GROUP_FRAME, gbg, &[goff]);
                            active_g0 = ActiveG0::FieldGles(goff);
                        }
                        t.field_gpu
                            .record_draws_gles(&mut pass, chunk_draws.as_slice());
                        active_vb0 = ActiveVb0::None;
                    } else {
                        let Some(dbg) = desktop_field_bg else {
                            continue;
                        };
                        if active_g0 != ActiveG0::FieldDesktop {
                            pass.set_bind_group(GROUP_FRAME, dbg, &[]);
                            active_g0 = ActiveG0::FieldDesktop;
                        }
                        t.field_gpu.record_draws(&mut pass, chunk_draws.as_slice());
                    }
                }
                Cmd::TerminalCached { draw, window } => {
                    let (Some(cache), Some(pipe), Some(t)) = (
                        self.glyph_cache.as_ref(),
                        cells_cached_pipe,
                        self.terminals.get(window),
                    ) else {
                        continue;
                    };
                    let Some(cbuf) = t.cached_buf.as_ref() else {
                        continue;
                    };
                    if t.cached_count == 0 {
                        continue;
                    }
                    bind_pipe!(ActivePipe::CellsCached, pipe);
                    let off = offset(*draw);
                    if active_g0 != ActiveG0::Draw(off) {
                        pass.set_bind_group(0, &slot.draw_bind_group, &[off]);
                        active_g0 = ActiveG0::Draw(off);
                    }
                    if active_g1 != ActiveG1::GlyphCache {
                        pass.set_bind_group(1, &cache.sample_bind_group, &[]);
                        active_g1 = ActiveG1::GlyphCache;
                    }
                    if active_vb0 != ActiveVb0::TerminalCached(*window) {
                        pass.set_vertex_buffer(0, cbuf.buf.slice(..));
                        active_vb0 = ActiveVb0::TerminalCached(*window);
                    }
                    pass.draw(0..6, 0..t.cached_count);
                }
                Cmd::Quad { draw, texture } => {
                    let Some(tex) = self.textures.get(texture) else {
                        continue;
                    };
                    let Some(bg) = tex.bind_group.as_ref() else {
                        continue;
                    };
                    if tex.is_nv12() {
                        let Some(p) = quad_nv12_pipe else {
                            continue;
                        };
                        bind_pipe!(ActivePipe::QuadNv12, p);
                    } else {
                        bind_pipe!(ActivePipe::Quad, quad_pipe);
                    }
                    let off = offset(*draw);
                    if active_g0 != ActiveG0::Draw(off) {
                        pass.set_bind_group(0, &slot.draw_bind_group, &[off]);
                        active_g0 = ActiveG0::Draw(off);
                    }
                    if active_g1 != ActiveG1::Texture(*texture) {
                        pass.set_bind_group(1, bg, &[]);
                        active_g1 = ActiveG1::Texture(*texture);
                    }
                    pass.draw(0..6, 0..1);
                }
                Cmd::PopupQuad { draw, texture } => {
                    let Some(tex) = self.textures.get(texture) else {
                        continue;
                    };
                    let Some(bg) = tex.bind_group.as_ref() else {
                        continue;
                    };
                    if tex.is_nv12() {
                        let Some(p) = popup_nv12_pipe else {
                            continue;
                        };
                        bind_pipe!(ActivePipe::PopupQuadNv12, p);
                    } else {
                        bind_pipe!(ActivePipe::PopupQuad, popup_pipe);
                    }
                    let off = offset(*draw);
                    if active_g0 != ActiveG0::Draw(off) {
                        pass.set_bind_group(0, &slot.draw_bind_group, &[off]);
                        active_g0 = ActiveG0::Draw(off);
                    }
                    if active_g1 != ActiveG1::Texture(*texture) {
                        pass.set_bind_group(1, bg, &[]);
                        active_g1 = ActiveG1::Texture(*texture);
                    }
                    pass.draw(0..6, 0..1);
                }
                Cmd::Overlay { draw, range } => {
                    let Some(p) = overlay_pipe else {
                        continue;
                    };
                    bind_pipe!(ActivePipe::Overlay, p);
                    let off = offset(*draw);
                    if active_g0 != ActiveG0::Draw(off) {
                        pass.set_bind_group(0, &slot.draw_bind_group, &[off]);
                        active_g0 = ActiveG0::Draw(off);
                    }
                    if active_vb0 != ActiveVb0::Shapes {
                        pass.set_vertex_buffer(0, slot.shape_buf.buf.slice(..));
                        active_vb0 = ActiveVb0::Shapes;
                    }
                    pass.draw(0..6, range.clone());
                }
            }
        }
    }
}

/// Zero-allocation stack buffer for per-chunk draw ranges (`<= 8` chunks = 524,288 slots inline,
/// spilling to a heap `Vec` only for giant single-field draws).
struct ChunkDrawBuf {
    inline: [(u32, Range<u32>); 8],
    len: usize,
    overflow: Vec<(u32, Range<u32>)>,
}

impl ChunkDrawBuf {
    fn new() -> Self {
        Self {
            inline: std::array::from_fn(|_| (0, 0..0)),
            len: 0,
            overflow: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.overflow.clear();
    }

    fn is_empty(&self) -> bool {
        self.len == 0 && self.overflow.is_empty()
    }

    fn push(&mut self, item: (u32, Range<u32>)) {
        if self.overflow.is_empty() && self.len < self.inline.len() {
            self.inline[self.len] = item;
            self.len += 1;
        } else {
            if self.overflow.is_empty() {
                self.overflow.extend_from_slice(&self.inline[..self.len]);
            }
            self.overflow.push(item);
        }
    }

    fn as_slice(&self) -> &[(u32, Range<u32>)] {
        if self.overflow.is_empty() {
            &self.inline[..self.len]
        } else {
            &self.overflow
        }
    }
}

/// Conservative 2D screen-space bounding box `[min_x, max_x, min_y, max_y]` for a clip-free HUD
/// layer (returns `None` when the layer contains clipped scroll regions).
fn hud_layer_bounds(
    layer: &crate::frame::HudLayerDraw<'_>,
    metrics: Option<&StageFontMetrics>,
) -> Option<[f32; 4]> {
    if !layer.draw_list.clips.is_empty() {
        return None;
    }
    let ox = layer.rect.x;
    let oy = layer.rect.y;
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;
    for r in &layer.draw_list.rects {
        let [x, y, w, h] = r.rect;
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        let pad = r.border_width.max(0.0) + 2.0;
        min_x = min_x.min(ox + x - pad);
        max_x = max_x.max(ox + x + w + pad);
        min_y = min_y.min(oy + y - pad);
        max_y = max_y.max(oy + y + h + pad);
        any = true;
    }
    for t in &layer.draw_list.texts {
        if t.font_px <= 0.0 || t.text.is_empty() {
            continue;
        }
        let w = metrics.map_or_else(
            || t.text.len() as f32 * t.font_px,
            |m| m.measure(&t.text, t.font_px),
        );
        let w = t.max_width.map_or(w, |mw| w.min(mw));
        min_x = min_x.min(ox + t.pos[0] - 2.0);
        max_x = max_x.max(ox + t.pos[0] + w + 2.0);
        min_y = min_y.min(oy + t.pos[1] - 2.0);
        max_y = max_y.max(oy + t.pos[1] + t.font_px + 2.0);
        any = true;
    }
    if !any {
        return Some([ox, ox, oy, oy]);
    }
    Some([min_x, max_x, min_y, max_y])
}

/// Upload `bytes` into `buf` only when non-empty and different from `uploaded`. Returns whether
/// `buf` reallocated (`GrowBuffer::write`).
fn sync_grow_buf(
    buf: &mut GrowBuffer,
    uploaded: &mut Vec<u8>,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    bytes: &[u8],
    uploaded_bytes: &mut u64,
) -> bool {
    if bytes.is_empty() || uploaded.as_slice() == bytes {
        return false;
    }
    let grew = buf.write(device, queue, bytes);
    uploaded.clear();
    uploaded.extend_from_slice(bytes);
    *uploaded_bytes += bytes.len() as u64;
    grew
}

fn sync_fixed_uniform<const N: usize>(
    buf: &wgpu::Buffer,
    uploaded: &mut Option<[u8; N]>,
    queue: &wgpu::Queue,
    bytes: &[u8],
    uploaded_bytes: &mut u64,
) {
    if uploaded
        .as_ref()
        .is_some_and(|prev| prev.as_slice() == bytes)
    {
        return;
    }
    queue.write_buffer(buf, 0, bytes);
    let mut copy = [0u8; N];
    copy.copy_from_slice(bytes);
    *uploaded = Some(copy);
    *uploaded_bytes += bytes.len() as u64;
}

fn create_gles_field_frame(
    device: &wgpu::Device,
    layouts: &FieldLayouts,
    world_camera_buf: &wgpu::Buffer,
    hud_camera_buf: &wgpu::Buffer,
    field_params_buf: &wgpu::Buffer,
    stride: u32,
) -> GlesFieldFrame {
    let draw_buf = GrowBuffer::new(
        device,
        "glyph-compose gles field draws",
        wgpu::BufferUsages::UNIFORM,
        u64::from(stride) * 64,
    );
    let world_frame_bg = layouts.create_gles_frame_bind_group(
        device,
        "glyph-compose gles world field bg (g0)",
        &GlesFrameResources {
            camera: world_camera_buf,
            params: field_params_buf,
            draw_uniform: &draw_buf.buf,
        },
    );
    let hud_frame_bg = layouts.create_gles_frame_bind_group(
        device,
        "glyph-compose gles hud field bg (g0)",
        &GlesFrameResources {
            camera: hud_camera_buf,
            params: field_params_buf,
            draw_uniform: &draw_buf.buf,
        },
    );
    GlesFieldFrame {
        draw_buf,
        world_frame_bg,
        hud_frame_bg,
        uploaded_draws: Vec::new(),
    }
}

fn create_gles_bake_frame(
    device: &wgpu::Device,
    layouts: &FieldLayouts,
    bake_camera_buf: &wgpu::Buffer,
    bake_params_buf: &wgpu::Buffer,
    stride: u32,
) -> GlesBakeFrame {
    let draw_buf = GrowBuffer::new(
        device,
        "glyph-compose gles glyph bake draws",
        wgpu::BufferUsages::UNIFORM,
        u64::from(stride) * 32,
    );
    let frame_bg = layouts.create_gles_frame_bind_group(
        device,
        "glyph-compose gles glyph bake bg (g0)",
        &GlesFrameResources {
            camera: bake_camera_buf,
            params: bake_params_buf,
            draw_uniform: &draw_buf.buf,
        },
    );
    GlesBakeFrame { draw_buf, frame_bg }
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

fn glyph_bake_field_params(softness: f32) -> FieldParams {
    // `FIELD_FLAG_TARGET_SRGB` is clear during bake, so raw linear geometric coverage is baked at
    // the exact active `softness` filter width and sqrt-encoded in `R8Unorm` (`FIELD_FLAG_BAKE_SQRT`)
    // so low coverages keep sub-LSB precision when `stage_cells_cached` applies `text_gamma < 1.0`.
    let mut fp = FieldParams::stage(1, false, 1.0, softness);
    fp.flags |= FIELD_FLAG_BAKE_SQRT;
    fp
}

fn create_glyph_cache(
    gpu: &GpuContext,
    quad_bgl: &wgpu::BindGroupLayout,
    layouts: &FieldLayouts,
    sampler: &wgpu::Sampler,
    text_softness: f32,
) -> Option<GlyphCacheGpu> {
    let format = pick_glyph_cache_format(&gpu.adapter)?;
    let max_dim = gpu.device.limits().max_texture_dimension_2d;
    let dim: u16 = if max_dim >= 1024 { 1024 } else { 512 };
    if u32::from(dim) > max_dim {
        return None;
    }

    let device = &gpu.device;
    let queue = &gpu.queue;
    let texture = device.create_texture(&wgpu::TextureDescriptor {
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
    let sample_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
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

    let dim_f = f32::from(dim);
    let bake_cam = FieldCameraUniform::new(
        hud_view_proj_y_up((dim_f, dim_f)),
        Vec3::ZERO,
        (dim_f, dim_f),
        1.0,
    );
    let bake_camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("glyph-compose glyph cache bake camera"),
        size: std::mem::size_of::<FieldCameraUniform>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&bake_camera_buf, 0, bytemuck::bytes_of(&bake_cam));

    let bake_params = glyph_bake_field_params(text_softness);
    let bake_params_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("glyph-compose glyph cache bake params"),
        size: std::mem::size_of::<FieldParams>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&bake_params_buf, 0, bytemuck::bytes_of(&bake_params));

    let desktop_bake = layouts.has_desktop_layouts().then(|| {
        let identity_group = GroupRow::default();
        let groups_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose glyph cache bake groups"),
            size: std::mem::size_of::<GroupRow>() as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&groups_buf, 0, bytemuck::bytes_of(&identity_group));

        let identity_clip = Mat4::IDENTITY.to_cols_array();
        let clip_boxes_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose glyph cache bake clip boxes"),
            size: 64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&clip_boxes_buf, 0, bytemuck::bytes_of(&identity_clip));

        let frame_bg = layouts.create_frame_bind_group(
            device,
            "glyph-compose glyph cache bake bg (g0)",
            &FieldFrameResources {
                camera: &bake_camera_buf,
                params: &bake_params_buf,
                groups: &groups_buf,
                clip_boxes: &clip_boxes_buf,
            },
        );
        DesktopBakeFrame {
            _groups_buf: groups_buf,
            _clip_boxes_buf: clip_boxes_buf,
            frame_bg,
        }
    });

    let bake_slots = std::array::from_fn(|_| GlyphBakeSlot::new(device, queue, layouts));

    Some(GlyphCacheGpu {
        atlas: GlyphCacheAtlas::new(dim, dim),
        format,
        _texture: texture,
        view,
        sample_bind_group,
        bake_slots,
        bake_slot_cursor: 0,
        bake_camera_buf,
        bake_params_buf,
        desktop_bake,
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

#[cfg(test)]
mod tests;

#[cfg(test)]
mod unit {
    use super::*;
    use crate::batch::{pack_rgba, quantize_glyph_px, unpack_rgba};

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
        assert_eq!(quantize_glyph_px(1.0, 1.0, 14.5, 15.5, 1.0), Some((14, 16)));
        assert_eq!(quantize_glyph_px(2.0, 1.0, 8.0, 16.0, 2.0), Some((32, 32)));
        assert_eq!(quantize_glyph_px(0.2, 0.2, 1.0, 1.0, 1.0), Some((1, 1)));
        assert_eq!(quantize_glyph_px(0.0, 1.0, 10.0, 20.0, 1.0), None);
        assert_eq!(quantize_glyph_px(1.0, f32::NAN, 10.0, 20.0, 1.0), None);
    }

    #[test]
    fn banded_slug_encoder_packs_tight_bbox_and_descending_bands() {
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
