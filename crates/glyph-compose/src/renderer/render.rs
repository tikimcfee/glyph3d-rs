//! Render orchestration: single-pass `render`, multi-target `render_batch`, TBDR pass skipping,
//! profiler timing collection, idle terminal eviction, and offscreen RGBA8 capture/readback.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use glam::Mat4;
use glyph_field::{FieldTargets, PipeMode as FieldPipeMode, SyncStats};
use glyph_font::GlyphCacheSync;
use glyph_gpu::gpu::GpuContext;
use glyph_wm::WindowId;

use crate::batch::FLAG_DEBUG_OVERDRAW;
use crate::frame::{ComposeFrame, GlyphRenderMode, WindowContent};

use super::frame_buffers::FrameBuffers;
use super::pipelines::{
    CACHED_KEY, NV12_NORMAL_SET, NV12_OVERDRAW_KEY, OVERDRAW_CACHED_KEY, OVERDRAW_SET, OVERLAY_KEY,
};
use super::plan::{Cmd, Plan};
use super::unfocused_fx::{FxPassSchedule, UnfocusedFxState};
use super::{
    lock_or_recover, ComposeStats, StageBatchPass, StageCompositor, StageTarget, OFFSCREEN_FORMAT,
    STAGE_DEPTH_FORMAT,
};

/// How long a readback waits for the device before treating it as hung.
pub(super) const READBACK_WAIT: Duration = Duration::from_secs(30);

/// Wall-clock time a terminal cache may go undrawn (on every output) before it is dropped.
pub(super) const TERMINAL_CACHE_IDLE_EVICT: Duration = Duration::from_secs(10);

/// Maximum passes packed into a single [`StageCompositor::render_batch`] sub-batch before
/// splitting into another submit (caps the double-buffered slot ring at `2 * 16 = 32` slots).
const MAX_BATCH_SUB_PASSES: usize = 16;

/// One world or HUD render-pass descriptor encoded by `StageCompositor::encode_pass`.
type PassDesc<'a> = (&'a str, bool, wgpu::LoadOp<wgpu::Color>, &'a [Cmd]);

/// Borrowed single-pass view shared by [`StageCompositor::render_inner`] and
/// [`StageCompositor::render_batch`].
#[derive(Clone, Copy)]
struct PassRef<'a> {
    target: &'a StageTarget<'a>,
    frame: &'a ComposeFrame<'a>,
    preserve_background: bool,
}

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

/// Wait for the GPU and read `color` (four bytes a texel) back, rows tightly packed.
pub(super) fn read_pixels(gpu: &GpuContext, color: &wgpu::Texture) -> Result<Vec<u8>, String> {
    glyph_gpu::readback_rgba8(gpu, color, false, READBACK_WAIT)
}

/// The clear colour: `frame.clear_color` is sRGB; an sRGB target clears in linear.
pub(super) fn clear_color(c: [f32; 4], target_srgb: bool) -> wgpu::Color {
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

impl StageCompositor {
    /// Drop terminal GPU caches that have gone undrawn for at least
    /// [`TERMINAL_CACHE_IDLE_EVICT`].
    fn evict_idle_terminals(&mut self, now: Instant) {
        self.terminals.retain(|_, t| {
            now.saturating_duration_since(t.last_used_at) < TERMINAL_CACHE_IDLE_EVICT
        });
    }

    /// Render one [`ComposeFrame`] into `target`.
    pub fn render(&mut self, gpu: &GpuContext, target: StageTarget<'_>, frame: &ComposeFrame<'_>) {
        self.render_inner(gpu, target, frame, false, false, Instant::now());
    }

    #[cfg(test)]
    pub(super) fn render_at(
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

    pub(super) fn take_plan(&mut self) -> Plan {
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

    pub(super) fn render_batch_at(
        &mut self,
        gpu: &GpuContext,
        passes: &[StageBatchPass<'_>],
        now: Instant,
    ) {
        if passes.is_empty() {
            return;
        }
        self.begin_frame_atlas(gpu, now);
        self.telemetry.render_index += 1;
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
                    matches!(w.content, WindowContent::Terminal { .. })
                        && seen_terms.contains(&w.id)
                });
                if conflicts && end > start {
                    break;
                }
                for w in passes[end].frame.windows {
                    if matches!(w.content, WindowContent::Terminal { .. })
                        && !seen_terms.contains(&w.id)
                    {
                        seen_terms.push(w.id);
                    }
                }
                end += 1;
            }
            let sub_refs: Vec<PassRef<'_>> = passes[start..end]
                .iter()
                .map(|p| PassRef {
                    target: &p.target,
                    frame: &p.frame,
                    preserve_background: p.preserve_background,
                })
                .collect();
            let min_ring_slots = (sub_refs.len() * 2).clamp(2, MAX_BATCH_SUB_PASSES * 2);
            self.render_sub_batch(
                gpu,
                &sub_refs,
                now,
                &mut batch_stats,
                &mut batch_sync,
                &mut batch_upload,
                false,
                min_ring_slots,
            );
            start = end;
        }

        self.telemetry.apply_totals(
            batch_stats,
            batch_sync,
            batch_upload.frame_bytes,
            batch_upload.fills_bytes,
            batch_upload.cached_bytes,
        );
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
                &self.stage_pipelines.draw_bgl,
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
        if self.textures.has_nv12() {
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
        sub: &[PassRef<'_>],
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
                pass.frame,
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
                self.plan_debug_overlays(&mut plan, pass.frame, view_proj, viewport, target_srgb);
                self.telemetry.stats.draws = plan.draws.len() as u32;
                self.telemetry.stats.shape_instances = plan.shapes.len() as u32;
            }
            slice_stats.accumulate(self.telemetry.stats);
            slice_sync.slot_bytes_uploaded +=
                self.telemetry.last_terminal_sync_stats.slot_bytes_uploaded;
            slice_sync.item_bytes_uploaded +=
                self.telemetry.last_terminal_sync_stats.item_bytes_uploaded;
            slice_sync.override_bytes_uploaded += self
                .telemetry
                .last_terminal_sync_stats
                .override_bytes_uploaded;
            slice_fills_bytes += self.telemetry.last_terminal_fills_bytes_uploaded;
            slice_cached_bytes += self.telemetry.last_terminal_cached_bytes_uploaded;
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

    #[expect(
        clippy::too_many_arguments,
        reason = "shared single/multi-pass render core threading state preservation and ring-slot sizing"
    )]
    fn render_sub_batch(
        &mut self,
        gpu: &GpuContext,
        sub: &[PassRef<'_>],
        now: Instant,
        batch_stats: &mut ComposeStats,
        batch_sync: &mut SyncStats,
        batch_upload: &mut BatchUploadTotals,
        preserve_state: bool,
        min_ring_slots: usize,
    ) {
        if !self.unfocused_fx_enabled() {
            self.unfocused_fx = None;
        }
        let field_targets: Vec<FieldTargets> = sub
            .iter()
            .map(|p| self.ensure_pass_resources(gpu, p.target, p.frame))
            .collect();

        let epoch0 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
        let (mut prepared, mut slice_stats, mut slice_sync, mut slice_fills, mut slice_cached) =
            self.plan_batch_slice(gpu, sub, &field_targets, false, now);
        let epoch1 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
        if epoch1 != epoch0 {
            self.return_prepared_plans(prepared);
            // Coverage atlas wrapped mid-frame: reset to empty and replan once so every window
            // and HUD layer references the same epoch.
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
                    let split_ring_slots = min_ring_slots.clamp(1, 2);
                    for i in 0..sub.len() {
                        self.render_sub_batch(
                            gpu,
                            &sub[i..=i],
                            now,
                            batch_stats,
                            batch_sync,
                            batch_upload,
                            preserve_state,
                            split_ring_slots,
                        );
                    }
                    return;
                }
                log::warn!(
                    "glyph-compose: frame exceeded glyph coverage atlas capacity; falling back to AnalyticSlug for this pass"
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

        // Single-pass renders pass `min_ring_slots = 1` (preserving lazy 1-slot VRAM); batched
        // multi-target submits request `>= 2` slots so consecutive batches never overwrite
        // in-flight buffers on Freedreno GLES 3.1 TBDR.
        self.ensure_frame_slots(gpu, min_ring_slots);
        let ring_len = self.frame_slots.len();
        let base_slot = self.frame_slot_cursor % ring_len;
        if !preserve_state {
            self.frame_slot_cursor = (base_slot + sub.len()) % ring_len;
        }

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

        if !preserve_state {
            if let (Some(last_pass), Some(last_prepared)) = (sub.last(), prepared.last()) {
                self.telemetry.stats = *batch_stats;
                self.record_scene_dump(
                    &last_prepared.plan,
                    last_pass.frame,
                    last_prepared.view_proj,
                    [last_pass.target.width, last_pass.target.height],
                );
            }
        }

        let any_unfocused_fx = prepared
            .iter()
            .any(|item| item.plan.unfocused_fx_range.is_some());
        let fx_schedules: Vec<Option<FxPassSchedule>> = if any_unfocused_fx {
            let blur_logical = self.unfocused_blur;
            let desaturate = self.unfocused_desaturate;
            let dim = self.unfocused_dim;
            let cache = self.stage_pipelines.cache();
            let fx = self
                .unfocused_fx
                .get_or_insert_with(|| UnfocusedFxState::new(&gpu.device));
            fx.begin_batch();
            let schedules: Vec<Option<FxPassSchedule>> = sub
                .iter()
                .zip(&prepared)
                .map(|(pass, item)| {
                    item.plan.unfocused_fx_range.as_ref().map(|_| {
                        fx.prepare_pass(
                            &gpu.device,
                            cache,
                            pass.target,
                            blur_logical,
                            desaturate,
                            dim,
                        )
                    })
                })
                .collect();
            fx.finish_batch_upload(&gpu.device, &gpu.queue);
            schedules
        } else {
            vec![None; sub.len()]
        };

        let encoder_label = if sub.len() == 1 && min_ring_slots == 1 {
            "glyph-compose-frame"
        } else {
            "glyph-compose-batch"
        };
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some(encoder_label),
            });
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
        for (i, ((pass, item), fx_sched)) in sub.iter().zip(&prepared).zip(fx_schedules).enumerate()
        {
            let slot_idx = (base_slot + i) % ring_len;
            if let (Some(fx_range), Some(sched)) = (item.plan.unfocused_fx_range.clone(), fx_sched)
            {
                let pre_cmds = &item.plan.world[..fx_range.start];
                let fx_cmds = &item.plan.world[fx_range.clone()];
                let post_cmds = &item.plan.world[fx_range.end..];

                // Draw floor grid + world empty-slot glows directly onto the target so they stay
                // untouched by unfocused tiled-pane blur/desaturate/dim.
                if !pre_cmds.is_empty() {
                    let pre_load = if item.preserve_background && !overdraw {
                        wgpu::LoadOp::Load
                    } else {
                        wgpu::LoadOp::Clear(item.clear)
                    };
                    let pre_query = profiler
                        .map(|p| p.borrow().begin_pass_query("stage_world_bg", &mut encoder));
                    self.encode_pass(
                        &mut encoder,
                        slot_idx,
                        pass.target,
                        item.field_targets,
                        "stage_world_bg",
                        false,
                        pre_load,
                        pre_cmds,
                        pre_query
                            .as_ref()
                            .and_then(|q| q.render_pass_timestamp_writes()),
                    );
                    if let (Some(p), Some(q)) = (profiler, pre_query) {
                        p.borrow().end_query(&mut encoder, q);
                    }
                }

                // Render ONLY unfocused tiled panes into a transparent offscreen scene.
                let fx = self
                    .unfocused_fx
                    .as_ref()
                    .expect("unfocused_fx prepared above");
                let scene_target = fx.scene_target(sched.key, pass.target);
                let bg_query = profiler.map(|p| {
                    p.borrow()
                        .begin_pass_query("stage_unfocused_scene", &mut encoder)
                });
                self.encode_pass(
                    &mut encoder,
                    slot_idx,
                    &scene_target,
                    item.field_targets,
                    "stage_unfocused_scene",
                    false,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    fx_cmds,
                    bg_query
                        .as_ref()
                        .and_then(|q| q.render_pass_timestamp_writes()),
                );
                if let (Some(p), Some(q)) = (profiler, bg_query) {
                    p.borrow().end_query(&mut encoder, q);
                }

                // Composite blurred/desaturated/dimmed unfocused panes over canvas / pre_cmds with
                // premultiplied alpha so canvas clear color, floor grid, and empty-slot glows stay
                // bit-exact untouched.
                let comp_load = if !pre_cmds.is_empty() || (item.preserve_background && !overdraw) {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(item.clear)
                };
                fx.encode_blur_and_composite(
                    gpu,
                    &mut encoder,
                    pass.target,
                    sched,
                    comp_load,
                    profiler.is_some(),
                );

                let post_passes: [Option<PassDesc<'_>>; 2] = [
                    (!post_cmds.is_empty()).then_some((
                        "stage_world",
                        false,
                        wgpu::LoadOp::Load,
                        post_cmds,
                    )),
                    (!item.plan.hud.is_empty()).then_some((
                        "stage_hud",
                        true,
                        wgpu::LoadOp::Load,
                        &item.plan.hud,
                    )),
                ];
                for (label, is_hud, load, cmds) in post_passes.into_iter().flatten() {
                    let query = profiler.map(|p| p.borrow().begin_pass_query(label, &mut encoder));
                    self.encode_pass(
                        &mut encoder,
                        slot_idx,
                        pass.target,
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
                continue;
            }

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
                    pass.target,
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
    pub(super) fn render_inner(
        &mut self,
        gpu: &GpuContext,
        target: StageTarget<'_>,
        frame: &ComposeFrame<'_>,
        preserve_state: bool,
        preserve_background: bool,
        now: Instant,
    ) {
        self.begin_frame_atlas(gpu, now);
        let saved = preserve_state.then(|| self.telemetry.snapshot());
        if !preserve_state {
            self.telemetry.render_index += 1;
        }
        self.telemetry.reset_pass_counters();

        let pass = PassRef {
            target: &target,
            frame,
            preserve_background,
        };
        let mut batch_stats = ComposeStats::default();
        let mut batch_sync = SyncStats::default();
        let mut batch_upload = BatchUploadTotals::default();
        self.render_sub_batch(
            gpu,
            &[pass],
            now,
            &mut batch_stats,
            &mut batch_sync,
            &mut batch_upload,
            preserve_state,
            1,
        );

        if let Some(prev) = saved {
            self.telemetry.restore(prev);
        } else {
            self.telemetry.apply_totals(
                batch_stats,
                batch_sync,
                batch_upload.frame_bytes,
                batch_upload.fills_bytes,
                batch_upload.cached_bytes,
            );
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
                self.telemetry.last_gpu_passes = next;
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
    pub(super) fn render_to_rgba_at(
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
}
