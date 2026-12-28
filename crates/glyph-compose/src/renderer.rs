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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use glyph_field::{Footprint, GlesDrawUniform, PipeMode as FieldPipeMode, SyncStats};
use glyph_field_derived::DerivedPipelines;
use glyph_font::FamilyId;
use glyph_gpu::gpu::GpuContext;
use glyph_port::{DebugOverlayFlags, StageShaderKind};
use glyph_text::SharedGlyphAtlas;
use glyph_ui::ThemeTokens;
use glyph_wm::{CameraProjection, WindowId};
use serde::{Deserialize, Serialize};

use crate::batch::{StageFont, StageFontMetrics, TextRenderConfig, DRAW_UNIFORM_SIZE};
use crate::fonts::load_stage_font;
use crate::frame::{ComposeFrame, CursorTrailDraw, GlyphRenderMode, WorldEmptySlot};

mod atlas;
mod debug;
mod encode;
mod frame_buffers;
mod glyph_cache;
mod pipelines;
mod plan;
mod reload;
mod render;
mod shader_state;
mod terminal;
mod textures;
mod unfocused_fx;
mod window;

#[cfg(test)]
mod tests;

pub use atlas::{ATLAS_MAX_ROWS, ATLAS_REBUILD_MIN_INTERVAL};

use atlas::{empty_placeholder_font_atlas, AtlasLifecycle};
use frame_buffers::{FrameBuffers, GrowBuffer};
use glyph_cache::{pick_glyph_cache_format, GlyphCacheGpu};
use plan::{AtlasPass, Cmd, Plan, UiTextRun};
use shader_state::StagePipelines;
use terminal::{CellScratch, TermCache};
use textures::{RegisteredViews, TextureStore};
use unfocused_fx::UnfocusedFxState;
use window::WindowBatchScratch;

/// Reverse-Z depth format shared by all `glyph-compose` output targets.
pub const STAGE_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Colour format [`StageCompositor::render_to_rgba`] renders and reads back.
pub const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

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
    pub(super) fn accumulate(&mut self, other: Self) {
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

/// Saved telemetry snapshot used to keep `preserve_state` (`CaptureOutput`) renders non-intrusive.
pub(super) struct TelemetrySnapshot {
    render_index: u64,
    stats: ComposeStats,
    last_terminal_sync_stats: SyncStats,
    last_frame_bytes_uploaded: u64,
    last_terminal_fills_bytes_uploaded: u64,
    last_terminal_cached_bytes_uploaded: u64,
}

/// Per-render diagnostic counters, upload byte accounting, GPU profiler timings, and scene dump.
#[derive(Default)]
pub(super) struct RenderTelemetry {
    pub(super) render_index: u64,
    pub(super) stats: ComposeStats,
    pub(super) last_terminal_sync_stats: SyncStats,
    pub(super) last_frame_bytes_uploaded: u64,
    pub(super) last_terminal_fills_bytes_uploaded: u64,
    pub(super) last_terminal_cached_bytes_uploaded: u64,
    /// Latest resolved GPU pass timings (ms) by profiler label.
    pub(super) last_gpu_passes: BTreeMap<String, f64>,
    /// The last render's plan summary (its slot `Vec` reused frame to frame).
    pub(super) last_dump: Option<SceneDump>,
}

impl RenderTelemetry {
    pub(super) fn snapshot(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            render_index: self.render_index,
            stats: self.stats,
            last_terminal_sync_stats: self.last_terminal_sync_stats.clone(),
            last_frame_bytes_uploaded: self.last_frame_bytes_uploaded,
            last_terminal_fills_bytes_uploaded: self.last_terminal_fills_bytes_uploaded,
            last_terminal_cached_bytes_uploaded: self.last_terminal_cached_bytes_uploaded,
        }
    }

    pub(super) fn restore(&mut self, snap: TelemetrySnapshot) {
        self.render_index = snap.render_index;
        self.stats = snap.stats;
        self.last_terminal_sync_stats = snap.last_terminal_sync_stats;
        self.last_frame_bytes_uploaded = snap.last_frame_bytes_uploaded;
        self.last_terminal_fills_bytes_uploaded = snap.last_terminal_fills_bytes_uploaded;
        self.last_terminal_cached_bytes_uploaded = snap.last_terminal_cached_bytes_uploaded;
    }

    pub(super) fn reset_pass_counters(&mut self) {
        self.stats = ComposeStats::default();
        self.last_terminal_sync_stats = SyncStats::default();
        self.last_frame_bytes_uploaded = 0;
        self.last_terminal_fills_bytes_uploaded = 0;
        self.last_terminal_cached_bytes_uploaded = 0;
    }

    pub(super) fn reset_plan_counters(&mut self) {
        self.stats = ComposeStats::default();
        self.last_terminal_sync_stats = SyncStats::default();
        self.last_terminal_fills_bytes_uploaded = 0;
        self.last_terminal_cached_bytes_uploaded = 0;
    }

    pub(super) fn apply_totals(
        &mut self,
        stats: ComposeStats,
        sync_stats: SyncStats,
        frame_bytes: u64,
        fills_bytes: u64,
        cached_bytes: u64,
    ) {
        self.stats = stats;
        self.last_terminal_sync_stats = sync_stats;
        self.last_frame_bytes_uploaded = frame_bytes;
        self.last_terminal_fills_bytes_uploaded = fills_bytes;
        self.last_terminal_cached_bytes_uploaded = cached_bytes;
    }
}

pub(super) fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Multi-output 3D `wgpu` compositor sharing one [`GpuContext`], one [`DerivedPipelines`] cache,
/// and one [`SharedGlyphAtlas`] across 1..N outputs and peer 3D hosts.
pub struct StageCompositor {
    target_format: wgpu::TextureFormat,
    footprint: Footprint,
    gles_downlevel: bool,
    theme: ThemeTokens,
    floor_grid: bool,
    floor_grid_color: [f32; 4],
    floor_grid_alpha: f32,
    unfocused_dim: f32,
    unfocused_blur: f32,
    unfocused_desaturate: f32,
    floating_shadow: bool,
    world_empty_slots: Vec<WorldEmptySlot>,
    cursor_trails: Vec<CursorTrailDraw>,
    glyph_mode: GlyphRenderMode,
    text_config: TextRenderConfig,
    debug_overlay: DebugOverlayFlags,
    /// Shared unified glyph pipelines (`@group(0)`/`@group(1)`/`@group(2)` + GLES downlevel).
    shared_pipelines: Arc<Mutex<DerivedPipelines>>,
    /// Shared unified GPU glyph + sparse colour-emoji atlas (`@group(1)`).
    shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
    /// Active font metrics and full-atlas rebuild / staleness state.
    atlas: AtlasLifecycle,
    /// Registered external/owned/imported slab textures and sampler.
    textures: TextureStore,
    /// Stage bind group layouts, shader modules, per-format pipelines, and reload override.
    stage_pipelines: StagePipelines,
    gles_draw_stride: u32,
    /// Supported texture format for the lazy `CachedAtlas` (`None` when adapter cannot back it).
    glyph_cache_format: Option<wgpu::TextureFormat>,
    /// Lazily allocated on the first frame requesting [`GlyphRenderMode::CachedAtlas`].
    glyph_cache: Option<GlyphCacheGpu>,
    /// Lazily allocated offscreen scene + Dual-Kawase blur/desaturate targets for unfocused tiled
    /// panes (`None` = 0 B VRAM whenever both `unfocused_blur` and `unfocused_desaturate` are 0).
    unfocused_fx: Option<UnfocusedFxState>,
    draw_stride: u64,
    /// Ring of disjoint per-pass GPU upload buffer sets (starts at len 1 for single-pass
    /// `render()`; lazily grows for `render_batch()`).
    frame_slots: Vec<FrameBuffers>,
    /// Next starting slot index in `frame_slots` (rotates across submits when `len > 1`).
    frame_slot_cursor: usize,
    terminals: HashMap<WindowId, TermCache>,
    scratch: CellScratch,
    window_batch_scratch: WindowBatchScratch,
    plan_pool: Vec<Plan>,
    draw_staging: Vec<u8>,
    gles_staging: Vec<u8>,
    telemetry: RenderTelemetry,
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
        *compositor.atlas.handed_out.get_mut() = true;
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
        let stage_pipelines = StagePipelines::new(device, &gpu.adapter);
        let textures = TextureStore::new(device);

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
                &stage_pipelines.draw_bgl,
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
            theme: ThemeTokens::default(),
            floor_grid: true,
            floor_grid_color: [0.28, 0.32, 0.40, 0.5],
            floor_grid_alpha: 1.0,
            unfocused_dim: 0.0,
            unfocused_blur: 0.0,
            unfocused_desaturate: 0.0,
            floating_shadow: true,
            world_empty_slots: Vec::new(),
            cursor_trails: Vec::new(),
            glyph_mode: GlyphRenderMode::default(),
            text_config,
            debug_overlay: DebugOverlayFlags::default(),
            shared_pipelines,
            shared_atlas,
            atlas: AtlasLifecycle::new(font_metrics, last_synced_slots),
            textures,
            stage_pipelines,
            gles_draw_stride,
            glyph_cache_format,
            glyph_cache: None,
            unfocused_fx: None,
            draw_stride,
            frame_slots: vec![primary_slot],
            frame_slot_cursor: 0,
            terminals: HashMap::new(),
            scratch: CellScratch::default(),
            window_batch_scratch: WindowBatchScratch::default(),
            plan_pool: Vec::new(),
            draw_staging: Vec::new(),
            gles_staging: Vec::new(),
            telemetry: RenderTelemetry::default(),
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
        self.telemetry.last_terminal_sync_stats.clone()
    }

    /// Exact bytes uploaded via `queue.write_buffer` into per-frame compositor buffers (`draws`,
    /// `shapes`, `cached_cells`, cameras, `FieldParams`, `groups`, `clip_boxes`, `ui_field`)
    /// during the last render (`0` on unchanged idle frames).
    #[must_use]
    pub const fn last_frame_upload_bytes(&self) -> u64 {
        self.telemetry.last_frame_bytes_uploaded
    }

    /// Exact bytes uploaded to terminal `fills_buf` vertex buffers during the last render (`0`
    /// when no terminal's cell fills, lines, panel, or cursor changed).
    #[must_use]
    pub const fn last_terminal_fills_upload_bytes(&self) -> u64 {
        self.telemetry.last_terminal_fills_bytes_uploaded
    }

    /// Exact bytes uploaded to terminal `cached_buf` vertex buffers during the last render (sub-
    /// range row sync in `CachedAtlas`, `0` on unchanged frames and in `AnalyticSlug`).
    #[must_use]
    pub const fn last_terminal_cached_upload_bytes(&self) -> u64 {
        self.telemetry.last_terminal_cached_bytes_uploaded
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

    /// Set the smooth opacity multiplier (`0.0..=1.0`) for the 3D floor grid during transitions.
    pub fn set_floor_grid_alpha(&mut self, alpha: f32) {
        self.floor_grid_alpha = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    /// Current 3D floor grid opacity multiplier (`0.0..=1.0`).
    #[must_use]
    pub const fn floor_grid_alpha(&self) -> f32 {
        self.floor_grid_alpha
    }

    /// Set dimming scrim (`0.0..=1.0`) drawn over unfocused window panes (`0.0` = off).
    pub fn set_unfocused_dim(&mut self, dim: f32) {
        self.unfocused_dim = if dim.is_finite() {
            dim.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    /// Current unfocused pane dimming scrim strength (`0.0..=1.0`).
    #[must_use]
    pub const fn unfocused_dim(&self) -> f32 {
        self.unfocused_dim
    }

    /// Set Gaussian/Kawase blur radius (`0.0..=64.0` px) applied to unfocused tiled panes
    /// (`0.0` = off, allocating zero offscreen targets).
    pub fn set_unfocused_blur(&mut self, blur: f32) {
        self.unfocused_blur = if blur.is_finite() {
            blur.clamp(0.0, 64.0)
        } else {
            0.0
        };
        if !self.unfocused_fx_enabled() {
            self.unfocused_fx = None;
        }
    }

    /// Current unfocused pane blur radius in logical pixels (`0.0..=64.0`).
    #[must_use]
    pub const fn unfocused_blur(&self) -> f32 {
        self.unfocused_blur
    }

    /// Set chroma desaturation strength (`0.0..=1.0`) applied to unfocused tiled panes (`0.0` = off).
    pub fn set_unfocused_desaturate(&mut self, desat: f32) {
        self.unfocused_desaturate = if desat.is_finite() {
            desat.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if !self.unfocused_fx_enabled() {
            self.unfocused_fx = None;
        }
    }

    /// Current unfocused pane desaturation strength (`0.0..=1.0`).
    #[must_use]
    pub const fn unfocused_desaturate(&self) -> f32 {
        self.unfocused_desaturate
    }

    /// Whether the offscreen unfocused-tiled-pane shader pass is active.
    pub(super) fn unfocused_fx_enabled(&self) -> bool {
        self.unfocused_blur > 0.001 || self.unfocused_desaturate > 0.001
    }

    /// GPU bytes currently held by the lazily allocated unfocused-pane offscreen scene/blur
    /// targets (`0` whenever both `unfocused_blur` and `unfocused_desaturate` are disabled).
    #[must_use]
    pub fn unfocused_fx_bytes(&self) -> u64 {
        self.unfocused_fx
            .as_ref()
            .map_or(0, UnfocusedFxState::gpu_bytes)
    }

    #[cfg(test)]
    pub(crate) fn unfocused_fx_target_allocs(&self) -> u64 {
        self.unfocused_fx
            .as_ref()
            .map_or(0, UnfocusedFxState::target_alloc_count)
    }

    /// Enable or disable elevated SDF drop shadows beneath floating window slabs.
    pub fn set_floating_shadow(&mut self, on: bool) {
        self.floating_shadow = on;
    }

    /// Whether elevated SDF drop shadows beneath floating window slabs are enabled.
    #[must_use]
    pub const fn floating_shadow(&self) -> bool {
        self.floating_shadow
    }

    /// Replace the world-space empty-slot cues rendered during the world pass.
    pub fn set_world_empty_slots(&mut self, slots: Vec<WorldEmptySlot>) {
        self.world_empty_slots = slots;
    }

    /// World-space empty-slot cues currently staged for the world pass.
    #[must_use]
    pub fn world_empty_slots(&self) -> &[WorldEmptySlot] {
        &self.world_empty_slots
    }

    /// Replace the world-space cursor comet trails rendered above window slabs.
    pub fn set_cursor_trails(&mut self, trails: Vec<CursorTrailDraw>) {
        self.cursor_trails = trails;
    }

    /// World-space cursor comet trails currently staged for the world pass.
    #[must_use]
    pub fn cursor_trails(&self) -> &[CursorTrailDraw] {
        &self.cursor_trails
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

    /// Update active compositor debug overlays (`OVERDRAW`, `WIREFRAME_BOUNDS`, `CLIP_BOXES`, `HIT_BOXES`).
    pub fn set_debug_overlay(&mut self, flags: DebugOverlayFlags) {
        if !flags.gpu_timestamps {
            self.telemetry.last_gpu_passes.clear();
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
        let mut s = self.compute_memory_stats();
        let fx_bytes = self.unfocused_fx_bytes();
        s.frame_buffer_bytes = s.frame_buffer_bytes.saturating_add(fx_bytes);
        s.total_tracked_bytes = s.total_tracked_bytes.saturating_add(fx_bytes);
        s
    }

    /// Snapshot of the last rendered CPU plan (`ControlCommand::DumpScene`); `None` before the
    /// first render.
    #[must_use]
    pub fn inspect_last_plan(&self) -> Option<SceneDump> {
        self.telemetry.last_dump.clone()
    }

    /// Most recent resolved GPU pass timings (milliseconds) collected via `GpuContext.profiler`,
    /// by pass label (`stage_world`, `stage_hud`). Empty without a profiler, and until the GPU
    /// has finished a profiled frame.
    #[must_use]
    pub fn last_gpu_passes_ms(&self) -> BTreeMap<String, f64> {
        self.telemetry.last_gpu_passes.clone()
    }

    /// What the last render did.
    #[must_use]
    pub fn stats(&self) -> ComposeStats {
        self.telemetry.stats
    }

    /// Drop a closed window's cached GPU state (its terminal fill buffer and `DerivedFieldGpu`).
    pub fn forget_window(&mut self, id: WindowId) {
        self.terminals.remove(&id);
    }
}
