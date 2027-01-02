//! How one window is drawn: [`StageCompositor::plan_window`] and its steps, back to front.

use std::ops::Range;
use std::time::Instant;

use glam::{Mat4, Vec2, Vec3, Vec4};
use glyph_field::{GlesDrawUniform, GroupRow};
use glyph_gpu::gpu::GpuContext;
use glyph_ui::ThemeTokens;
use glyph_wm::{Bounds3D, ClipBox, Rect2D, Transform3D};

use super::terminal::{TermCache, TermView};
use super::{lock_or_recover, AtlasPass, Cmd, Plan, StageCompositor, TextureEncoding, UiTextRun};
use crate::batch::{
    clamp_src_rect, hazard_draw_uniform, hazard_overlay, push_ui_rects, slab_model,
    src_rect_coverage, unpack_rgba, z, DrawUniform, ShapeInstance, FLAG_FORCE_OPAQUE,
    FLAG_PREMULTIPLIED, FLAG_TEXTURE_SRGB_VALUES, HAZARD_BAR_HEIGHT_PX, HAZARD_BORDER_PX,
    HAZARD_STRIPE_PERIOD_PX, HAZARD_WASH_ALPHA,
};
use crate::frame::{GlyphRenderMode, SurfaceOverlay, WindowContent, WindowDraw};

/// What every window of a frame is planned with.
pub(super) struct PlanPass {
    pub view_proj: Mat4,
    pub viewport: (f32, f32),
    pub target_srgb: bool,
    /// For windows that don't choose their own.
    pub glyph_mode: GlyphRenderMode,
    /// The coverage atlas as this plan found it (`None`: every glyph is analytic).
    pub atlas: Option<AtlasPass>,
    /// Wall-clock timestamp of the render pass (stamps `TermCache::last_used_at`).
    pub now: Instant,
    /// When `true`, skip the per-slab [`StageCompositor::plan_unfocused_dim`] scrim on unfocused
    /// tiled panes because the unfocused-fx composite pass applies `unfocused_dim` instead
    /// (unfocused floating slabs still keep their per-slab dimming scrim).
    pub skip_tiled_unfocused_dim: bool,
}

/// Whether `w` belongs to the unfocused tiled background group eligible for `unfocused_blur` and
/// `unfocused_desaturate` (floating, focused, and urgent panes stay razor-sharp in foreground).
#[inline]
pub(super) fn is_unfocused_tiled(w: &WindowDraw<'_>) -> bool {
    !w.focused && !w.urgent && !w.floating
}

/// Partition filter for [`StageCompositor::plan_windows`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowFilter {
    All,
    UnfocusedTiledOnly,
    ForegroundOnly,
}

impl WindowFilter {
    #[inline]
    fn matches(self, w: &WindowDraw<'_>) -> bool {
        match self {
            Self::All => true,
            Self::UnfocusedTiledOnly => is_unfocused_tiled(w),
            Self::ForegroundOnly => !is_unfocused_tiled(w),
        }
    }
}

impl PlanPass {
    /// The atlas glyphs drawn as `mode` come from.
    pub fn atlas_for(&self, mode: GlyphRenderMode) -> Option<AtlasPass> {
        self.atlas.filter(|_| mode == GlyphRenderMode::CachedAtlas)
    }

    fn uniform(&self, w: &WindowDraw<'_>, clip: Option<&ClipBox>) -> DrawUniform {
        DrawUniform::new(
            self.view_proj,
            slab_model(w.transform),
            clip,
            w.opacity.clamp(0.0, 1.0),
            0.0,
            self.target_srgb,
        )
    }
}

#[derive(Default)]
struct TerminalCmds {
    ink: Option<Cmd>,
    cached: Option<Cmd>,
    overflow: Option<Cmd>,
}

/// Reusable scratch lists for grouping non-overlapping opaque slabs into pipeline-batched passes.
#[derive(Default)]
pub(super) struct WindowBatchScratch {
    indices: Vec<usize>,
    aabbs: Vec<[f32; 4]>,
    slabs: Vec<BatchSlab>,
    quads: Vec<Cmd>,
    term_ink: Vec<Cmd>,
    term_overflow: Vec<Cmd>,
    term_cached: Vec<Cmd>,
    cached_text: Vec<Cmd>,
}

impl WindowBatchScratch {
    fn clear(&mut self) {
        self.indices.clear();
        self.aabbs.clear();
        self.slabs.clear();
        self.quads.clear();
        self.term_ink.clear();
        self.term_overflow.clear();
        self.term_cached.clear();
        self.cached_text.clear();
    }
}

struct BatchSlab {
    window_idx: usize,
    content: Rect2D,
    base: DrawUniform,
    draw: u32,
    group_id: u32,
    group_row: GroupRow,
    clip_box_arr: Option<[f32; 16]>,
    atlas: Option<AtlasPass>,
}

impl BatchSlab {
    fn as_slab<'a>(&self, w: &'a WindowDraw<'a>) -> Slab<'a> {
        Slab {
            w,
            content: self.content,
            base: self.base,
            draw: self.draw,
            group_id: self.group_id,
            group_row: self.group_row,
            clip_box_arr: self.clip_box_arr,
            atlas: self.atlas,
        }
    }
}

struct OutsetFrameStyle {
    color: [f32; 4],
    width: f32,
    glow: [f32; 4],
    glow_w: f32,
}

/// Local Z for the unfocused pane dimming scrim: strictly above content/titlebar (`z::TITLE = 0.6`),
/// strictly below the outset focus/border frame (`z::FRAME = 0.9`).
const UNFOCUSED_DIM_Z: f32 = 0.85;

/// Elevated SDF drop shadow geometry for floating window slabs (`SHAPE_MODE_SHADOW`).
const FLOATING_SHADOW_SPREAD: f32 = 2.0;
const FLOATING_SHADOW_OFFSET_Y: f32 = 8.0;
const FLOATING_SHADOW_BLUR: f32 = 28.0;
const FLOATING_SHADOW_COLOR: [f32; 4] = [0.0, 0.0, 0.0, 0.46];
/// Slightly behind the slab's backing panel (`z::PANEL = 0.0`) so the panel and rounded corners
/// render cleanly on top of the shadow penumbra.
const FLOATING_SHADOW_Z: f32 = -0.05;

fn outset_frame_style(theme: &ThemeTokens, w: &WindowDraw<'_>) -> Option<OutsetFrameStyle> {
    let border_w = if theme.border_width.is_finite() {
        theme.border_width.clamp(0.0, 64.0)
    } else {
        1.0
    };
    let focus_w = if theme.focus_border_width.is_finite() {
        theme.focus_border_width.clamp(0.0, 64.0)
    } else {
        glyph_ui::theme::DEFAULT_FOCUS_BORDER_WIDTH
    };
    let focus_glow_w = if theme.focus_glow_width.is_finite() {
        theme.focus_glow_width.clamp(0.0, 128.0)
    } else {
        glyph_ui::theme::DEFAULT_FOCUS_GLOW_WIDTH
    };
    let focus_glow_a = if theme.focus_glow_alpha.is_finite() {
        theme.focus_glow_alpha.clamp(0.0, 1.0)
    } else {
        glyph_ui::theme::DEFAULT_FOCUS_GLOW_ALPHA
    };
    let (color, width, glow, glow_w) = if w.urgent {
        let c = theme.border_urgent.0;
        let bw = (focus_w.max(border_w) * 1.15).clamp(1.25, 64.0);
        let (gw, ga) = if focus_glow_w > 0.0 && focus_glow_a > 0.0 {
            (focus_glow_w.max(3.0), focus_glow_a.max(0.28))
        } else {
            (0.0, 0.0)
        };
        (c, bw, [c[0], c[1], c[2], c[3] * ga], gw)
    } else if w.focused {
        let c = theme.border_focused.0;
        let hairline = [c[0], c[1], c[2], (c[3] * 0.92).min(0.92)];
        let (gw, ga) = if focus_glow_w > 0.0 && focus_glow_a > 0.0 {
            (focus_glow_w, focus_glow_a)
        } else {
            (0.0, 0.0)
        };
        (hairline, focus_w, [c[0], c[1], c[2], c[3] * ga], gw)
    } else {
        (theme.border_subtle.0, border_w, [0.0; 4], 0.0_f32)
    };
    let has_border = width > 0.0 && color[3] > 0.0;
    let has_glow = glow_w > 0.0 && glow[3] > 0.0;
    if !has_border && !has_glow {
        return None;
    }
    Some(OutsetFrameStyle {
        color,
        width,
        glow,
        glow_w,
    })
}

/// Whether `w` can participate in pipeline-grouped batching with other non-overlapping opaque slabs.
/// Translucent slabs (`opacity < 1.0`), `MODE_HAZARD` kill-armed windows, windows with clipped
/// `Below`/`Above` subsurface overlays, and `WindowContent::Ui` slabs carrying `UiClipRegion`
/// sub-clips always stay in strict back-to-front painter's order.
fn window_batch_eligible(w: &WindowDraw<'_>) -> bool {
    w.opacity >= 1.0
        && !(w.kill_arm_progress.is_finite() && w.kill_arm_progress > 0.0)
        && !w.overlays.iter().any(|ov| ov.clipped_to_parent)
        && !matches!(w.content, WindowContent::Ui(list) if !list.clips.is_empty())
}

/// Conservative projected NDC 2D bounding box `[min_x, max_x, min_y, max_y]` of `w` including its
/// outset frame margin and (when enabled on a floating slab) elevated drop-shadow extent. Returns
/// `None` if any corner lies behind the camera (`clip.w <= 1e-4`), forcing conservative sequential
/// painter's order.
fn projected_ndc_bounds(
    view_proj: Mat4,
    w: &WindowDraw<'_>,
    theme: &ThemeTokens,
    floating_shadow: bool,
) -> Option<[f32; 4]> {
    let frame_pad =
        outset_frame_style(theme, w).map_or(0.0, |s| s.width.max(0.0) + s.glow_w.max(0.0) + 2.0);
    let (pad_left, pad_right, pad_top, pad_bottom, min_z) = if floating_shadow && w.floating {
        let shadow_x = FLOATING_SHADOW_SPREAD + FLOATING_SHADOW_BLUR + 1.5;
        let shadow_top = (FLOATING_SHADOW_SPREAD + FLOATING_SHADOW_BLUR - FLOATING_SHADOW_OFFSET_Y
            + 1.5)
            .max(0.0);
        let shadow_bottom =
            FLOATING_SHADOW_SPREAD + FLOATING_SHADOW_OFFSET_Y + FLOATING_SHADOW_BLUR + 1.5;
        (
            frame_pad.max(shadow_x),
            frame_pad.max(shadow_x),
            frame_pad.max(shadow_top),
            frame_pad.max(shadow_bottom),
            FLOATING_SHADOW_Z,
        )
    } else {
        (frame_pad, frame_pad, frame_pad, frame_pad, 0.0)
    };
    let x0 = -pad_left;
    let y0 = -pad_top;
    let x1 = w.bounds.width + pad_right;
    let y1 = w.bounds.height + pad_bottom;
    let mvp = view_proj * slab_model(w.transform);
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for lz in [min_z, z::FRAME] {
        for (lx, ly) in [(x0, y0), (x1, y0), (x0, y1), (x1, y1)] {
            let clip = mvp * Vec4::new(lx, ly, lz, 1.0);
            if !clip.w.is_finite() || clip.w <= 1e-4 {
                return None;
            }
            let inv_w = 1.0 / clip.w;
            let nx = clip.x * inv_w;
            let ny = clip.y * inv_w;
            if !nx.is_finite() || !ny.is_finite() {
                return None;
            }
            min_x = min_x.min(nx);
            max_x = max_x.max(nx);
            min_y = min_y.min(ny);
            max_y = max_y.max(ny);
        }
    }
    let eps = 1e-4;
    Some([min_x - eps, max_x + eps, min_y - eps, max_y + eps])
}

fn aabbs_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[1] && b[0] < a[1] && a[2] < b[3] && b[2] < a[3]
}

/// The window being planned.
struct Slab<'a> {
    w: &'a WindowDraw<'a>,
    /// Slab-local rect below the title bar.
    content: Rect2D,
    /// What each of its `DrawUniform` draws starts from: transform, clip box and opacity.
    base: DrawUniform,
    /// The draw its own shapes and cached text share.
    draw: u32,
    /// Unified `DerivedField` group row, group table ID, and optional clip matrix.
    group_id: u32,
    group_row: GroupRow,
    clip_box_arr: Option<[f32; 16]>,
    atlas: Option<AtlasPass>,
}

impl Slab<'_> {
    fn rect(&self) -> [f32; 4] {
        [0.0, 0.0, self.w.bounds.width, self.w.bounds.height]
    }

    /// Whether the content is a terminal whose opaque grid covers the whole slab.
    fn is_all_terminal(&self) -> bool {
        let WindowContent::Terminal {
            screen, cell_size, ..
        } = &self.w.content
        else {
            return false;
        };
        let grid_w = f32::from(screen.cols) * cell_size.0.max(0.0);
        let grid_h = f32::from(screen.rows) * cell_size.1.max(0.0);
        self.w.title_bar.is_none()
            && grid_w + 0.5 >= self.w.bounds.width
            && grid_h + 0.5 >= self.w.bounds.height
    }
}

/// Where a window's child surfaces sit relative to it.
#[derive(Clone, Copy, PartialEq)]
enum OverlayBand {
    /// Clipped subsurfaces behind the content.
    Below,
    /// Clipped subsurfaces in front of the content.
    Above,
    /// Popups: unclipped, over every window.
    Popup,
}

impl OverlayBand {
    fn of(ov: &SurfaceOverlay) -> Self {
        match (ov.clipped_to_parent, ov.z_order < 0) {
            (false, _) => Self::Popup,
            (true, true) => Self::Below,
            (true, false) => Self::Above,
        }
    }

    /// Local z of the `rank`th of `count` overlays. Clipped ones share a fixed depth however many
    /// there are, so they never reach the next layer.
    fn z(self, rank: usize, count: usize) -> f32 {
        let share = (rank as f32 + 1.0) / (count as f32 + 1.0);
        match self {
            Self::Below => z::CONTENT + 0.002 + share * 0.006,
            Self::Above => z::CONTENT + 0.02 + share * 0.35,
            Self::Popup => z::FRAME + 16.0 + rank as f32 * 0.25,
        }
    }
}

impl StageCompositor {
    /// Plan every window slab of a frame, batching contiguous runs of opaque non-overlapping slabs
    /// by pipeline (`Shapes`/`TerminalFills` → `Quad` → `TerminalCached`/`CellsCached` →
    /// `TerminalInk`/`TerminalOverflow` + merged `FieldText` → outset `Shapes`) while strictly
    /// preserving back-to-front painter's order for overlapping, translucent (`opacity < 1.0`),
    /// kill-armed (`MODE_HAZARD`), subsurface-overlay, or debug-overdraw slabs.
    pub(super) fn plan_windows(
        &mut self,
        gpu: &GpuContext,
        plan: &mut Plan,
        pass: &PlanPass,
        windows: &[WindowDraw<'_>],
        filter: WindowFilter,
    ) {
        if windows.len() <= 1 || self.debug_overlay.overdraw || self.is_batching_disabled() {
            for w in windows {
                if filter.matches(w) {
                    self.plan_window(gpu, plan, pass, w);
                }
            }
            return;
        }
        let mut bs = std::mem::take(&mut self.window_batch_scratch);
        bs.clear();
        for (idx, w) in windows.iter().enumerate() {
            if !filter.matches(w) {
                continue;
            }
            if !window_batch_eligible(w) {
                self.flush_window_batch(gpu, plan, pass, windows, &mut bs);
                self.plan_window(gpu, plan, pass, w);
                continue;
            }
            let Some(aabb) =
                projected_ndc_bounds(pass.view_proj, w, &self.theme, self.floating_shadow)
            else {
                self.flush_window_batch(gpu, plan, pass, windows, &mut bs);
                self.plan_window(gpu, plan, pass, w);
                continue;
            };
            if bs.aabbs.iter().any(|&prev| aabbs_overlap(prev, aabb)) {
                self.flush_window_batch(gpu, plan, pass, windows, &mut bs);
            }
            bs.indices.push(idx);
            bs.aabbs.push(aabb);
        }
        self.flush_window_batch(gpu, plan, pass, windows, &mut bs);
        self.window_batch_scratch = bs;
    }

    fn build_slab<'a>(plan: &mut Plan, pass: &PlanPass, w: &'a WindowDraw<'a>) -> Slab<'a> {
        let atlas = pass.atlas_for(w.glyph_mode.unwrap_or(pass.glyph_mode));
        let base = pass.uniform(w, w.clip.as_ref());
        let mut group_row = GroupRow::from_trs(
            w.transform.translation.to_array(),
            w.transform.rotation.to_array(),
            [w.transform.scale; 3],
            [1.0, 1.0, 1.0, w.opacity.clamp(0.0, 1.0)],
        );
        let clip_box_arr = w.clip.as_ref().map(|c| {
            let clip_id = plan.push_clip_box(c);
            group_row.set_clip_box_id(clip_id);
            c.world_to_unit.to_cols_array()
        });
        let group_id = plan.push_field_group(group_row);
        Slab {
            w,
            content: w.content_rect(),
            base,
            draw: plan.push_draw(AtlasPass::sampled_by(atlas, base)),
            group_id,
            group_row,
            clip_box_arr,
            atlas,
        }
    }

    fn flush_window_batch(
        &mut self,
        gpu: &GpuContext,
        plan: &mut Plan,
        pass: &PlanPass,
        windows: &[WindowDraw<'_>],
        bs: &mut WindowBatchScratch,
    ) {
        if bs.indices.is_empty() {
            return;
        }
        if bs.indices.len() == 1 {
            let idx = bs.indices[0];
            bs.clear();
            self.plan_window(gpu, plan, pass, &windows[idx]);
            return;
        }

        for &window_idx in &bs.indices {
            let slab = Self::build_slab(plan, pass, &windows[window_idx]);
            bs.slabs.push(BatchSlab {
                window_idx,
                content: slab.content,
                base: slab.base,
                draw: slab.draw,
                group_id: slab.group_id,
                group_row: slab.group_row,
                clip_box_arr: slab.clip_box_arr,
                atlas: slab.atlas,
            });
        }

        // Phase 1 (shapes_pipe): floating drop shadows, backing panels, and terminal hard-rect
        // fills — one contiguous `shapes_pipe` burst before switching to quad/glyph pipelines.
        for s in &bs.slabs {
            let slab = s.as_slab(&windows[s.window_idx]);
            self.plan_floating_shadow(plan, pass, &slab);
            self.plan_panel(plan, &slab);
        }
        for s in &bs.slabs {
            let slab = s.as_slab(&windows[s.window_idx]);
            let cmds = self.plan_terminal_cmds(gpu, plan, &slab, pass.now);
            bs.term_ink.extend(cmds.ink);
            bs.term_cached.extend(cmds.cached);
            bs.term_overflow.extend(cmds.overflow);
        }

        // Phase 2 (quad_pipe): textured slab contents.
        for s in &bs.slabs {
            let slab = s.as_slab(&windows[s.window_idx]);
            self.plan_texture_into(&mut bs.quads, plan, &slab);
        }
        plan.world.append(&mut bs.quads);

        // Collect slab UI/titlebar text runs so cached-atlas tiles emit in Phase 3 before
        // `FieldText` in Phase 4, matching sequential `plan_window` blend order identically.
        let batch_field_start = plan.ui_slots.len() as u32;
        let mut batch_gles_spans: Vec<(u32, Range<u32>)> = Vec::new();
        let mut first_field_draw: Option<u32> = None;
        for s in &bs.slabs {
            let slab = s.as_slab(&windows[s.window_idx]);
            let prev_slots = plan.ui_slots.len();
            let prev_cached = plan.cached_cells.len() as u32;
            self.append_slab_text_runs(plan, &slab, &mut batch_gles_spans);
            let new_cached = plan.cached_cells.len() as u32;
            if new_cached > prev_cached {
                bs.cached_text.push(Cmd::CellsCached {
                    draw: slab.draw,
                    range: prev_cached..new_cached,
                });
            }
            if plan.ui_slots.len() > prev_slots {
                first_field_draw.get_or_insert(slab.draw);
            }
        }
        let batch_field_end = plan.ui_slots.len() as u32;

        // Phase 3 (cells_cached_pipe): TerminalCached + cached UI/titlebar text.
        plan.world.append(&mut bs.term_cached);
        plan.world.append(&mut bs.cached_text);

        // Phase 4 (field_pipe): TerminalInk + TerminalOverflow + ONE merged FieldText draw.
        plan.world.append(&mut bs.term_ink);
        plan.world.append(&mut bs.term_overflow);
        if batch_field_end > batch_field_start {
            plan.world.push(Cmd::FieldText {
                draw: first_field_draw.unwrap_or(0),
                range: batch_field_start..batch_field_end,
                gles_spans: batch_gles_spans,
            });
        }

        // Phase 5 (shapes_pipe): optional unfocused dimming scrims (`UNFOCUSED_DIM_Z = 0.85`)
        // and outset focus/border frames (`z::FRAME = 0.9`, depth-writing) drawn in one
        // contiguous `shapes_pipe` burst after slab interiors so scrims darken unfocused content
        // and frames' half-pixel interior AA band (`-0.5 * aa < d <= 0.0`) blends over content
        // instead of depth-rejecting lower-Z interior fragments.
        for s in &bs.slabs {
            let slab = s.as_slab(&windows[s.window_idx]);
            self.plan_unfocused_dim(plan, pass, &slab);
            self.plan_frame(plan, pass, &slab);
        }

        // Deferred unclipped popups (appended to `plan.popups`, drawn after all slabs).
        for s in &bs.slabs {
            let slab = s.as_slab(&windows[s.window_idx]);
            if !slab.w.overlays.is_empty() {
                self.plan_overlays(plan, &slab, OverlayBand::Popup, &pass.uniform(slab.w, None));
            }
        }

        bs.clear();
    }

    /// Record everything `w` draws, back to front.
    pub(super) fn plan_window(
        &mut self,
        gpu: &GpuContext,
        plan: &mut Plan,
        pass: &PlanPass,
        w: &WindowDraw<'_>,
    ) {
        let slab = Self::build_slab(plan, pass, w);
        self.plan_floating_shadow(plan, pass, &slab);
        self.plan_panel(plan, &slab);
        if !w.overlays.is_empty() {
            self.plan_overlays(plan, &slab, OverlayBand::Below, &slab.base);
        }
        self.plan_terminal(gpu, plan, &slab, pass.now);
        self.plan_texture(plan, &slab);
        if !w.overlays.is_empty() {
            self.plan_overlays(plan, &slab, OverlayBand::Above, &slab.base);
        }
        self.plan_slab_text(plan, &slab);
        self.plan_ui_clips(plan, pass, &slab);
        self.plan_unfocused_dim(plan, pass, &slab);
        self.plan_frame(plan, pass, &slab);
        self.plan_kill_warning(plan, &slab);
        if !w.overlays.is_empty() {
            self.plan_overlays(plan, &slab, OverlayBand::Popup, &pass.uniform(w, None));
        }
    }

    /// Elevated soft SDF drop shadow behind a floating window slab (`SHAPE_MODE_SHADOW`).
    fn plan_floating_shadow(&self, plan: &mut Plan, pass: &PlanPass, slab: &Slab<'_>) {
        if !self.floating_shadow || !slab.w.floating {
            return;
        }
        let [x, y, w, h] = slab.rect();
        if w <= 0.0 || h <= 0.0 || !slab.w.opacity.is_finite() || slab.w.opacity <= 0.0 {
            return;
        }
        let pad_world =
            (FLOATING_SHADOW_SPREAD + FLOATING_SHADOW_OFFSET_Y + FLOATING_SHADOW_BLUR + 1.5)
                * slab.w.transform.scale.abs();
        let clip = slab.w.clip.as_ref().map(|c| expand_clip_box(c, pad_world));
        let draw = plan.push_draw(pass.uniform(slab.w, clip.as_ref()));
        let shadow = glyph_ui::UiShadow {
            rect: [
                x - FLOATING_SHADOW_SPREAD,
                y - FLOATING_SHADOW_SPREAD + FLOATING_SHADOW_OFFSET_Y,
                w + 2.0 * FLOATING_SHADOW_SPREAD,
                h + 2.0 * FLOATING_SHADOW_SPREAD,
            ],
            color: FLOATING_SHADOW_COLOR,
            radius: self.theme.radius_md.max(0.0),
            blur: FLOATING_SHADOW_BLUR,
            z: 0.0,
        };
        let shapes = plan.shapes(draw, |out| {
            out.push(ShapeInstance::from_shadow(
                &shadow,
                0.0,
                0.0,
                FLOATING_SHADOW_Z,
            ));
        });
        plan.world.extend(shapes);
    }

    /// Subtle dark scrim over unfocused, non-urgent panes so the focused pane stands out.
    fn plan_unfocused_dim(&self, plan: &mut Plan, pass: &PlanPass, slab: &Slab<'_>) {
        if slab.w.focused || slab.w.urgent {
            return;
        }
        if pass.skip_tiled_unfocused_dim && !slab.w.floating {
            return;
        }
        let alpha = if self.unfocused_dim.is_finite() {
            self.unfocused_dim.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if alpha <= 0.001 || slab.w.bounds.width <= 0.0 || slab.w.bounds.height <= 0.0 {
            return;
        }
        let scrim = plan.shapes(slab.draw, |out| {
            out.push(ShapeInstance::new(
                slab.rect(),
                [0.0, 0.0, 0.0, alpha],
                [0.0; 4],
                0.0,
                self.theme.radius_md,
                UNFOCUSED_DIM_Z,
            ));
        });
        plan.world.extend(scrim);
    }

    /// The backing panel, the content's own shapes and the title bar's.
    fn plan_panel(&self, plan: &mut Plan, slab: &Slab<'_>) {
        let (theme, content) = (&self.theme, slab.content);
        let fill = match &slab.w.content {
            WindowContent::Terminal { screen, .. } => unpack_rgba(screen.default_bg | 0xFF00_0000),
            _ => theme.bg_panel.0,
        };
        // A square slab its terminal fills would only paint the same pixels twice.
        let covered =
            theme.radius_md <= 0.0 && self.atlas.font_metrics.is_some() && slab.is_all_terminal();
        let shapes = plan.shapes(slab.draw, |out| {
            if !covered {
                out.push(ShapeInstance::new(
                    slab.rect(),
                    fill,
                    [0.0; 4],
                    0.0,
                    theme.radius_md,
                    z::PANEL,
                ));
            }
            match &slab.w.content {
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
                WindowContent::Terminal { .. } | WindowContent::Texture { .. } => {}
            }
            if let Some(title) = slab.w.title_bar {
                push_ui_rects(title, 0.0, 0.0, z::TITLE, out);
            }
        });
        plan.world.extend(shapes);
    }

    /// Terminal content: hard-rect fills (`stage_shapes.wgsl`) followed immediately by the
    /// terminal's fixed-grid `DerivedField` ink draw (or `CachedAtlas` tiles + `DerivedField`
    /// emoji/oversized overflow).
    fn plan_terminal(&mut self, gpu: &GpuContext, plan: &mut Plan, slab: &Slab<'_>, now: Instant) {
        let cmds = self.plan_terminal_cmds(gpu, plan, slab, now);
        plan.world.extend(cmds.ink);
        plan.world.extend(cmds.cached);
        plan.world.extend(cmds.overflow);
    }

    fn plan_terminal_cmds(
        &mut self,
        gpu: &GpuContext,
        plan: &mut Plan,
        slab: &Slab<'_>,
        now: Instant,
    ) -> TerminalCmds {
        let mut cmds = TerminalCmds::default();
        let WindowContent::Terminal {
            screen,
            cell_size,
            cursor_visible,
            cursor_focused,
            selection,
        } = &slab.w.content
        else {
            return cmds;
        };
        let Some(metrics) = self.atlas.font_metrics.as_ref().map(|m| m.layout_copy()) else {
            return cmds;
        };
        let window = slab.w.id;
        let view = TermView {
            screen,
            cell: (cell_size.0.max(0.0), cell_size.1.max(0.0)),
            content_origin: (slab.content.x, slab.content.y),
            group_id: slab.group_id,
            cursor_visible: *cursor_visible,
            cursor_focused: *cursor_focused,
            selection: *selection,
            atlas: slab.atlas,
        };

        if !self.terminals.contains_key(&window) {
            let (y_off, glyph_h) = metrics.fitted_outline_px(view.cell);
            let item = glyph_field::ItemParamsGpu::terminal(
                slab.group_id,
                slab.content.x,
                -slab.content.y,
                z::CONTENT + z::TERM_INK,
                view.cell.0,
                view.cell.1,
                glyph_h,
                y_off,
            );
            let pipelines = self.lock_pipelines();
            let cache = TermCache::new(
                gpu,
                pipelines.layouts(),
                screen.cols,
                screen.rows,
                item,
                view.atlas.is_some() && self.glyph_cache.is_some(),
                now,
            );
            drop(pipelines);
            self.terminals.insert(window, cache);
        }

        let (fills_count, grid_slots, field_non_blank, cached_count, current_item, outcome) = {
            let cache = self
                .terminals
                .get_mut(&window)
                .expect("terminal cache inserted above");
            cache.last_used_at = now;
            let mut shared = lock_or_recover(&self.shared_atlas);
            let cache_atlas = self.glyph_cache.as_mut().map(|c| &mut c.atlas);
            let outcome = cache.update(
                gpu,
                &view,
                shared.font_atlas_mut(),
                &metrics,
                cache_atlas,
                &mut self.scratch,
            );
            (
                cache.fills_count,
                cache.grid_slots,
                cache.field_non_blank,
                cache.cached_count,
                cache.current_item,
                outcome,
            )
        };

        self.telemetry.last_terminal_sync_stats.slot_bytes_uploaded +=
            outcome.sync_stats.slot_bytes_uploaded;
        self.telemetry.last_terminal_sync_stats.item_bytes_uploaded +=
            outcome.sync_stats.item_bytes_uploaded;
        self.telemetry
            .last_terminal_sync_stats
            .override_bytes_uploaded += outcome.sync_stats.override_bytes_uploaded;
        self.telemetry.last_terminal_fills_bytes_uploaded += outcome.fills_bytes_uploaded;
        self.telemetry.last_terminal_cached_bytes_uploaded += outcome.cached_bytes_uploaded;
        if let Some(rows) = outcome.rows_rebuilt {
            self.telemetry.stats.terminal_uploads += 1;
            self.telemetry.stats.terminal_rows_rebuilt += rows;
        }

        // Terminal fills draw in terminal-content-local pixels (`content.xy` folded into model)
        // right BEFORE terminal ink, preserving exact reverse-Z depth ordering.
        let mut fills_u = slab.base;
        fills_u.model = (slab_model(slab.w.transform)
            * Mat4::from_translation(Vec3::new(slab.content.x, slab.content.y, 0.0)))
        .to_cols_array_2d();
        fills_u.params[1] = z::CONTENT;
        let fills_draw = plan.push_draw(fills_u);
        if fills_count > 0 {
            plan.world.push(Cmd::TerminalFills {
                draw: fills_draw,
                window,
            });
        }

        let gles_draw_fn = |plan: &mut Plan| {
            self.gles_downlevel.then(|| {
                plan.push_gles_draw(GlesDrawUniform::new(
                    slab.group_row,
                    current_item,
                    slab.clip_box_arr,
                    slab.group_id,
                ))
            })
        };

        if slab.atlas.is_none() {
            self.telemetry.stats.terminal_instances += grid_slots;
            if grid_slots > 0 {
                let gles_draw = gles_draw_fn(plan);
                cmds.ink = Some(Cmd::TerminalInk {
                    draw: fills_draw,
                    window,
                    gles_draw,
                });
            }
            return cmds;
        }

        self.telemetry.stats.terminal_instances += cached_count + field_non_blank;
        if cached_count > 0 {
            let mut grid = slab.base;
            grid.rect = [slab.content.x, slab.content.y, 0.0, 0.0];
            grid.aux = [view.cell.0, view.cell.1, 0.0, 0.0];
            grid.params[1] = z::CONTENT;
            let cached_draw = plan.push_draw(AtlasPass::sampled_by(slab.atlas, grid));
            cmds.cached = Some(Cmd::TerminalCached {
                draw: cached_draw,
                window,
            });
        }
        if field_non_blank > 0 {
            let gles_draw = gles_draw_fn(plan);
            cmds.overflow = Some(Cmd::TerminalOverflow {
                draw: fills_draw,
                window,
                gles_draw,
            });
        }
        cmds
    }

    /// Texture content, anchored to the top left of the content rect.
    fn plan_texture(&mut self, plan: &mut Plan, slab: &Slab<'_>) {
        if let Some(cmd) = self.build_texture_cmd(plan, slab) {
            plan.world.push(cmd);
        }
    }

    fn plan_texture_into(&mut self, out: &mut Vec<Cmd>, plan: &mut Plan, slab: &Slab<'_>) {
        if let Some(cmd) = self.build_texture_cmd(plan, slab) {
            out.push(cmd);
        }
    }

    fn build_texture_cmd(&mut self, plan: &mut Plan, slab: &Slab<'_>) -> Option<Cmd> {
        let &WindowContent::Texture {
            texture_id: texture,
            size_px,
            expect_px,
            premultiplied,
            src_rect,
        } = &slab.w.content
        else {
            return None;
        };
        let flags = self.texture_flags(texture, premultiplied)?;
        let content = slab.content;
        let mut q = slab.base;
        q.rect = [content.x, content.y, content.width, content.height];
        q.aux = [size_px.0, size_px.1, expect_px.0, expect_px.1].map(|v| v as f32);
        // `expect_px` counts texels at the crop's scale, so a crop covers `src.wh / expect_px` of
        // the content. A stale frame from before a resize is trimmed to it, 1:1, not squashed.
        if let Some(mut src) = src_rect.and_then(|r| clamp_src_rect(r, size_px)) {
            if expect_px.0 > 0 {
                src[2] = src[2].min(expect_px.0 as f32);
            }
            if expect_px.1 > 0 {
                src[3] = src[3].min(expect_px.1 as f32);
            }
            let cover = src_rect_coverage(src, expect_px);
            q.rect[2] *= cover[0];
            q.rect[3] *= cover[1];
            q.set_src_rect(src);
        }
        q.color = self.theme.bg_panel.0;
        q.params[1] = z::CONTENT + 0.01;
        q.add_flags(flags);
        let draw = plan.push_draw(q);
        Some(Cmd::Quad { draw, texture })
    }

    /// The child surfaces of `w` in `band`, by `z_order`; popups wait in `plan.popups` until every
    /// window is down.
    fn plan_overlays(
        &mut self,
        plan: &mut Plan,
        slab: &Slab<'_>,
        band: OverlayBand,
        base: &DrawUniform,
    ) {
        if slab.w.overlays.is_empty() {
            return;
        }
        let mut overlays: Vec<&SurfaceOverlay> = (slab.w.overlays.iter())
            .filter(|ov| OverlayBand::of(ov) == band)
            .collect();
        overlays.sort_by_key(|ov| ov.z_order);
        let count = overlays.len();
        for (rank, ov) in overlays.into_iter().enumerate() {
            if ov.size.0 <= 0.0 || ov.size.1 <= 0.0 || ov.size_px.0 == 0 || ov.size_px.1 == 0 {
                continue;
            }
            let texture = ov.texture_id;
            let Some(flags) = self.texture_flags(texture, ov.premultiplied) else {
                continue;
            };
            let (x, y) = (slab.content.x + ov.offset.0, slab.content.y + ov.offset.1);
            let (px_w, px_h) = (ov.size_px.0 as f32, ov.size_px.1 as f32);
            let mut q = *base;
            q.rect = [x, y, ov.size.0, ov.size.1];
            q.aux = [px_w, px_h, px_w, px_h];
            // A crop is stretched across the logical size (`wp_viewport` destination).
            if let Some(src) = ov.src_rect.and_then(|r| clamp_src_rect(r, ov.size_px)) {
                q.set_src_rect(src);
            }
            q.params[1] = band.z(rank, count);
            q.add_flags(flags);
            let draw = plan.push_draw(q);
            match band {
                OverlayBand::Popup => plan.popups.push(Cmd::PopupQuad { draw, texture }),
                _ => plan.world.push(Cmd::Quad { draw, texture }),
            }
        }
    }

    /// The flags a quad reads registered texture `id` with; `None`, and counted, without one.
    fn texture_flags(&mut self, id: u64, premultiplied: bool) -> Option<u32> {
        let Some(tex) = self.textures.get(id) else {
            self.telemetry.stats.missing_textures += 1;
            log::debug!("glyph-compose: texture {id} not registered");
            return None;
        };
        match &tex.views {
            super::RegisteredViews::Single(_) => {
                let mut flags = 0;
                if tex.encoding == TextureEncoding::SrgbValues {
                    flags |= FLAG_TEXTURE_SRGB_VALUES;
                }
                if premultiplied {
                    flags |= FLAG_PREMULTIPLIED;
                }
                if tex.force_opaque {
                    flags |= FLAG_FORCE_OPAQUE;
                }
                Some(flags)
            }
            super::RegisteredViews::Nv12 { range, .. } => {
                let mut flags = 0;
                if *range == super::Nv12ColorRange::Full {
                    flags |= crate::batch::FLAG_NV12_FULL_RANGE;
                }
                Some(flags)
            }
        }
    }

    /// Append one slab's text runs (content UI/placeholder + title bar) directly into `plan`
    /// without allocating an intermediate `Vec<UiTextRun>`.
    fn append_slab_text_runs(
        &mut self,
        plan: &mut Plan,
        slab: &Slab<'_>,
        gles_spans: &mut Vec<(u32, Range<u32>)>,
    ) {
        let Some(metrics) = self.atlas.font_metrics.as_ref().map(|m| m.layout_copy()) else {
            return;
        };
        let (color, font_px) = (self.theme.text_primary.0, self.theme.font_px);
        let content = slab.content;
        match &slab.w.content {
            WindowContent::Ui(list) if !list.texts.is_empty() => {
                self.append_ui_text_runs(
                    plan,
                    &metrics,
                    slab.group_id,
                    slab.group_row,
                    slab.clip_box_arr,
                    slab.atlas,
                    list.texts.iter().map(|t| UiTextRun {
                        text: &t.text,
                        x: t.pos[0] + content.x,
                        y: t.pos[1] + content.y,
                        font_px: t.font_px,
                        face: crate::batch::face_for_ui_style(t.style),
                        color: t.color,
                        max_width: t.max_width,
                        z: z::CONTENT + t.z * z::UI_SCALE + z::UI_TEXT_BIAS,
                    }),
                    gles_spans,
                );
            }
            WindowContent::Placeholder { label, .. } if !label.is_empty() => {
                let c = content.center();
                let width = metrics.measure(label, font_px).min(content.width);
                let run = UiTextRun {
                    text: label,
                    x: c.x - 0.5 * width,
                    y: c.y - 0.5 * font_px,
                    font_px,
                    face: glyph_font::Face::Regular,
                    color,
                    max_width: Some(content.width),
                    z: z::CONTENT + z::UI_TEXT_BIAS + 0.01,
                };
                self.append_ui_text_runs(
                    plan,
                    &metrics,
                    slab.group_id,
                    slab.group_row,
                    slab.clip_box_arr,
                    slab.atlas,
                    std::iter::once(run),
                    gles_spans,
                );
            }
            WindowContent::Ui(_)
            | WindowContent::Placeholder { .. }
            | WindowContent::Terminal { .. }
            | WindowContent::Texture { .. } => {}
        }
        if let Some(title) = slab.w.title_bar {
            if !title.texts.is_empty() {
                self.append_ui_text_runs(
                    plan,
                    &metrics,
                    slab.group_id,
                    slab.group_row,
                    slab.clip_box_arr,
                    slab.atlas,
                    title.texts.iter().map(|t| UiTextRun {
                        text: &t.text,
                        x: t.pos[0],
                        y: t.pos[1],
                        font_px: t.font_px,
                        face: crate::batch::face_for_ui_style(t.style),
                        color: t.color,
                        max_width: t.max_width,
                        z: z::TITLE + t.z * z::UI_SCALE + z::UI_TEXT_BIAS,
                    }),
                    gles_spans,
                );
            }
        }
    }

    /// Text on the slab: the content's, a placeholder's centred label, and the title bar's.
    fn plan_slab_text(&mut self, plan: &mut Plan, slab: &Slab<'_>) {
        if self.atlas.font_metrics.is_none() {
            return;
        }
        let cached_start = plan.cached_cells.len() as u32;
        let field_start = plan.ui_slots.len() as u32;
        let mut gles_spans = Vec::new();
        self.append_slab_text_runs(plan, slab, &mut gles_spans);
        let cached_end = plan.cached_cells.len() as u32;
        let field_end = plan.ui_slots.len() as u32;
        if cached_end > cached_start {
            plan.world.push(Cmd::CellsCached {
                draw: slab.draw,
                range: cached_start..cached_end,
            });
        }
        if field_end > field_start {
            plan.world.push(Cmd::FieldText {
                draw: slab.draw,
                range: field_start..field_end,
                gles_spans,
            });
        }
    }

    /// Clipped UI sub-regions (`list.clips`) inside a `WindowContent::Ui` slab, each bounded by
    /// an oriented 3D [`ClipBox`] in the slab's plane (intersected against both `slab.content`
    /// and any narrower slab-plane `slab.w.clip`).
    fn plan_ui_clips(&mut self, plan: &mut Plan, pass: &PlanPass, slab: &Slab<'_>) {
        let WindowContent::Ui(list) = &slab.w.content else {
            return;
        };
        if list.clips.is_empty() {
            return;
        }
        let metrics = self.atlas.font_metrics.as_ref().map(|m| m.layout_copy());
        let content = slab.content;
        for region in &list.clips {
            if region.rects.is_empty() && region.texts.is_empty() {
                continue;
            }
            let Some(clip_rect) =
                slab_ui_clip_rect(slab.w.transform, content, slab.w.clip.as_ref(), region.rect)
            else {
                continue;
            };
            let sub_clip = slab_sub_clip_box(slab.w.transform, slab.w.bounds.depth, clip_rect);
            let draw = plan.push_draw(AtlasPass::sampled_by(
                slab.atlas,
                pass.uniform(slab.w, Some(&sub_clip)),
            ));
            if !region.rects.is_empty() {
                let shapes = plan.shapes(draw, |out| {
                    out.extend(
                        region
                            .rects
                            .iter()
                            .map(|r| ShapeInstance::from_ui(r, content.x, content.y, z::CONTENT)),
                    );
                });
                plan.world.extend(shapes);
            }
            if let Some(metrics) = metrics.as_ref() {
                if !region.texts.is_empty() {
                    let clip_id = plan.push_clip_box(&sub_clip);
                    let mut group_row = GroupRow::from_trs(
                        slab.w.transform.translation.to_array(),
                        slab.w.transform.rotation.to_array(),
                        [slab.w.transform.scale; 3],
                        [1.0, 1.0, 1.0, slab.w.opacity.clamp(0.0, 1.0)],
                    );
                    group_row.set_clip_box_id(clip_id);
                    let group_id = plan.push_field_group(group_row);
                    let cached_start = plan.cached_cells.len() as u32;
                    let field_start = plan.ui_slots.len() as u32;
                    let mut gles_spans = Vec::new();
                    self.append_ui_text_runs(
                        plan,
                        metrics,
                        group_id,
                        group_row,
                        Some(sub_clip.world_to_unit.to_cols_array()),
                        slab.atlas,
                        region.texts.iter().map(|t| UiTextRun {
                            text: &t.text,
                            x: t.pos[0] + content.x,
                            y: t.pos[1] + content.y,
                            font_px: t.font_px,
                            face: crate::batch::face_for_ui_style(t.style),
                            color: t.color,
                            max_width: t.max_width,
                            z: z::CONTENT + t.z * z::UI_SCALE + z::UI_TEXT_BIAS,
                        }),
                        &mut gles_spans,
                    );
                    let cached_end = plan.cached_cells.len() as u32;
                    let field_end = plan.ui_slots.len() as u32;
                    if cached_end > cached_start {
                        plan.world.push(Cmd::CellsCached {
                            draw,
                            range: cached_start..cached_end,
                        });
                    }
                    if field_end > field_start {
                        plan.world.push(Cmd::FieldText {
                            draw,
                            range: field_start..field_end,
                            gles_spans,
                        });
                    }
                }
            }
        }
    }

    /// The outset window frame: focus and urgency as four non-overlapping thin strips outside
    /// `slab.rect()` (leaving the slab interior completely unshaded) plus a subtle outer halo.
    /// Falls back to a single quad on tiny slabs where strips would overlap. An invisible frame
    /// isn't drawn, so tiled GPUs don't shade discarded fragments.
    fn plan_frame(&self, plan: &mut Plan, pass: &PlanPass, slab: &Slab<'_>) {
        const SHAPE_MODE_OUTSET_FRAME: f32 = 3.0;
        let Some(style) = outset_frame_style(&self.theme, slab.w) else {
            return;
        };
        // Expand the slab's clip box outward just enough for the outset hairline + halo + AA
        // fringe so the frame sits cleanly outside content without clipping itself away.
        let pad_world = (style.width + style.glow_w + 1.5) * slab.w.transform.scale.abs();
        let clip = slab.w.clip.as_ref().map(|c| expand_clip_box(c, pad_world));
        let mut uniform = pass.uniform(slab.w, clip.as_ref());
        uniform.aux[0] = style.glow_w;

        let slab_rect = slab.rect();
        let [x, y, w, h] = slab_rect;
        let outer_pad = style.width.max(0.0) + style.glow_w.max(0.0) + 2.0;
        let radius = self.theme.radius_md.clamp(0.0, 0.5 * w.min(h).max(0.0));
        // Bound the local-px width of 1 screen pixel (even at the farthest perspective corner) so
        // the inner strip margin always covers the entire anti-aliased edge (`d > -0.5 * aa`).
        let mvp = pass.view_proj * slab_model(slab.w.transform);
        let mut max_w = (mvp * Vec4::new(0.5 * w, 0.5 * h, z::FRAME, 1.0)).w;
        for (cx, cy) in [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)] {
            let cw = (mvp * Vec4::new(cx, cy, z::FRAME, 1.0)).w;
            if cw.is_finite() {
                max_w = max_w.max(cw);
            }
        }
        let aa_pad = if max_w.is_finite() && max_w > 1e-4 {
            let inv_w = 1.0 / max_w;
            let dx = Vec2::new(
                mvp.x_axis.x * pass.viewport.0 * 0.5,
                mvp.x_axis.y * pass.viewport.1 * 0.5,
            )
            .length()
                * inv_w;
            let dy = Vec2::new(
                mvp.y_axis.x * pass.viewport.0 * 0.5,
                mvp.y_axis.y * pass.viewport.1 * 0.5,
            )
            .length()
                * inv_w;
            let px_per_local = dx.min(dy);
            if px_per_local.is_finite() && px_per_local > 1e-3 {
                (1.5 / px_per_local + 2.0).clamp(4.0, 32.0)
            } else {
                32.0
            }
        } else {
            32.0
        };
        let inner_pad = radius + aa_pad;
        let use_strips = !self.is_single_quad_frame_forced()
            && w > 2.0 * inner_pad + 1.0
            && h > 2.0 * inner_pad + 1.0;

        if use_strips {
            uniform.rect = slab_rect;
        }
        let draw = plan.push_draw(uniform);
        let frame = plan.shapes(draw, |out| {
            let make_shape = |rect: [f32; 4]| {
                let mut border = ShapeInstance::new(
                    rect,
                    style.glow,
                    style.color,
                    style.width,
                    self.theme.radius_md,
                    z::FRAME,
                );
                border.style[3] = SHAPE_MODE_OUTSET_FRAME;
                border
            };
            if use_strips {
                let (x0, x1) = (x - outer_pad, x + w + outer_pad);
                let (y0, y1) = (y - outer_pad, y + h + outer_pad);
                let (ix0, ix1) = (x + inner_pad, x + w - inner_pad);
                let (iy0, iy1) = (y + inner_pad, y + h - inner_pad);
                out.push(make_shape([x0, y0, x1 - x0, iy0 - y0]));
                out.push(make_shape([x0, iy1, x1 - x0, y1 - iy1]));
                out.push(make_shape([x0, iy0, ix0 - x0, iy1 - iy0]));
                out.push(make_shape([ix1, iy0, x1 - ix1, iy1 - iy0]));
            } else {
                out.push(make_shape(slab_rect));
            }
        });
        plan.world.extend(frame);
    }

    /// The hazard stripes and countdown bar of a window armed for a permanent kill.
    fn plan_kill_warning(&self, plan: &mut Plan, slab: &Slab<'_>) {
        let (armed, rect) = (slab.w.kill_arm_progress, slab.rect());
        let [_, _, width, height] = rect;
        if !(armed.is_finite() && armed > 0.0 && width > 0.0 && height > 0.0) {
            return;
        }
        let border = HAZARD_BORDER_PX.min(0.18 * width.min(height)).max(2.0);
        let draw = plan.push_draw(hazard_draw_uniform(
            slab.base,
            armed,
            HAZARD_STRIPE_PERIOD_PX,
            HAZARD_BAR_HEIGHT_PX.min(0.10 * height),
            HAZARD_WASH_ALPHA,
        ));
        let stripes = hazard_overlay(rect, border, self.theme.radius_md, z::HAZARD);
        let hazard = plan.shapes(draw, |out| out.push(stripes));
        plan.world.extend(hazard);
    }
}

/// Intersect a `UiClipRegion::rect` (content-local `[x, y, w, h]`) with `content` and any
/// narrower slab-aligned `slab_clip`, returning the resulting slab-local `[ix, iy, iw, ih]`.
fn slab_ui_clip_rect(
    transform: Transform3D,
    content: Rect2D,
    slab_clip: Option<&ClipBox>,
    region_rect: [f32; 4],
) -> Option<[f32; 4]> {
    let [rx, ry, rw, rh] = region_rect;
    if !rx.is_finite()
        || !ry.is_finite()
        || !rw.is_finite()
        || !rh.is_finite()
        || rw <= 0.0
        || rh <= 0.0
        || !content.x.is_finite()
        || !content.y.is_finite()
        || !content.width.is_finite()
        || !content.height.is_finite()
        || content.width <= 0.0
        || content.height <= 0.0
    {
        return None;
    }
    let mut x0 = (content.x + rx).max(content.x);
    let mut y0 = (content.y + ry).max(content.y);
    let mut x1 = (content.x + rx + rw).min(content.right());
    let mut y1 = (content.y + ry + rh).min(content.bottom());
    if !(x1 > x0 && y1 > y0) {
        return None;
    }
    if let Some(clip) = slab_clip {
        // Express `clip` in slab-local surface coordinates (`+X` right, `+Y` down, `z = 0`).
        // Any slab-aligned `ClipBox::from_slab` (including narrower slot-clamped or `Unfurl`
        // clips at arbitrary 3D orientation/scale) reduces to independent 1D intervals on `x`
        // and `y`.
        let m = clip.world_to_unit * slab_model(transform);
        if !m.is_finite() {
            return None;
        }
        if m.x_axis.x.abs() > 1e-7 {
            if m.y_axis.x.abs() <= 1e-4 * m.x_axis.x.abs() {
                let a = (-1.0 - m.w_axis.x) / m.x_axis.x;
                let b = (1.0 - m.w_axis.x) / m.x_axis.x;
                x0 = x0.max(a.min(b));
                x1 = x1.min(a.max(b));
            }
        } else if m.y_axis.x.abs() <= 1e-7 && m.w_axis.x.abs() > 1.0001 {
            return None;
        }
        if m.y_axis.y.abs() > 1e-7 {
            if m.x_axis.y.abs() <= 1e-4 * m.y_axis.y.abs() {
                let a = (-1.0 - m.w_axis.y) / m.y_axis.y;
                let b = (1.0 - m.w_axis.y) / m.y_axis.y;
                y0 = y0.max(a.min(b));
                y1 = y1.min(a.max(b));
            }
        } else if m.x_axis.y.abs() <= 1e-7 && m.w_axis.y.abs() > 1.0001 {
            return None;
        }
        if m.x_axis.z.abs() <= 1e-7
            && m.y_axis.z.abs() <= 1e-7
            && m.z_axis.z.abs() <= 1e-7
            && m.w_axis.z.abs() > 1.0001
        {
            return None;
        }
    }
    let iw = x1 - x0;
    let ih = y1 - y0;
    (iw > 0.0 && ih > 0.0 && x0.is_finite() && y0.is_finite() && iw.is_finite() && ih.is_finite())
        .then_some([x0, y0, iw, ih])
}

/// Build an oriented 3D [`ClipBox`] in the slab's exact plane for slab-local `[ix, iy, iw, ih]`.
fn slab_sub_clip_box(transform: Transform3D, depth: f32, rect: [f32; 4]) -> ClipBox {
    let [ix, iy, iw, ih] = rect;
    let sub_transform = Transform3D {
        translation: transform.transform_point(Vec3::new(ix, -iy, 0.0)),
        rotation: transform.rotation,
        scale: transform.scale,
    };
    ClipBox::from_slab(sub_transform, Bounds3D::volume(iw, ih, depth))
}

/// Expand a `ClipBox` outward along its local X and Y axes by `pad_world` world units so an outset
/// window frame survives its own slab clip while remaining bounded by rotated/slot-clamped clips.
fn expand_clip_box(clip: &ClipBox, pad_world: f32) -> ClipBox {
    if !(pad_world.is_finite() && pad_world > 0.0) {
        return *clip;
    }
    let m = clip.world_to_unit;
    let scale_axis = |row: Vec4| {
        let inv_half = row.truncate().length();
        if inv_half.is_finite() && inv_half > 1e-6 {
            1.0 / (1.0 + pad_world * inv_half)
        } else {
            1.0
        }
    };
    let sx = scale_axis(m.row(0));
    let sy = scale_axis(m.row(1));
    ClipBox {
        world_to_unit: Mat4::from_scale(Vec3::new(sx, sy, 1.0)) * m,
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use crate::camera::StageCamera;
    use crate::frame::ComposeFrame;
    use crate::renderer::OFFSCREEN_FORMAT;
    use glyph_ui::{Color, ThemeTokens, UiDrawList, UiRect};
    use glyph_wm::{Bounds3D, OutputId, Transform3D, WindowId};

    #[test]
    fn expand_clip_box_admits_outset_margin_and_keeps_far_points_clipped() {
        let slab = Transform3D::from_translation(Vec3::new(100.0, -50.0, 0.0));
        let bounds = Bounds3D::flat(200.0, 120.0);
        let clip = ClipBox::from_slab(slab, bounds);
        let expanded = expand_clip_box(&clip, 4.0);
        let model = slab_model(slab);

        // A point 2 px outside the left/top edges is rejected by the raw clip, admitted by expanded.
        let outside_near = model.transform_point3(Vec3::new(-2.0, -2.0, z::FRAME));
        assert!(!clip.contains_world(outside_near));
        assert!(expanded.contains_world(outside_near));

        // A point 6 px outside remains clipped.
        let outside_far = model.transform_point3(Vec3::new(-6.0, 60.0, z::FRAME));
        assert!(!expanded.contains_world(outside_far));

        // Degenerate zero-scale clip stays completely clipped after expansion.
        let zero = ClipBox::from_slab(
            Transform3D {
                scale: 0.0,
                ..Transform3D::IDENTITY
            },
            bounds,
        );
        assert!(!expand_clip_box(&zero, 4.0).contains_world(Vec3::ZERO));
    }

    #[test]
    fn projected_ndc_bounds_pads_by_full_outset_outer_pad() {
        let mut theme = ThemeTokens::dark();
        theme.border_width = 1.25;
        theme.border_focused = Color::rgba(0.25, 0.60, 1.0, 1.0);
        let ui = UiDrawList::new(100.0, 80.0);
        let make = |id: u64, x: f32| WindowDraw {
            id: WindowId(id),
            transform: Transform3D::from_translation(Vec3::new(x, -40.0, 0.0)),
            bounds: Bounds3D::flat(100.0, 80.0),
            clip: None,
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Ui(&ui),
            overlays: &[],
            glyph_mode: None,
        };
        let w1 = make(1, 20.0);
        let style = outset_frame_style(&theme, &w1).expect("focused frame style");
        let outer_pad = style.width.max(0.0) + style.glow_w.max(0.0) + 2.0;
        // Gap between `w1` (x=20..120) and `w2` is `2 * (outer_pad - 0.5)`: their `+ 2.0`
        // outer_pad halos overlap by 1.0 local px, whereas the old `+ 0.75` pad would miss it!
        let gap = 2.0 * (outer_pad - 0.5);
        let w2 = make(2, 120.0 + gap);

        let cam = StageCamera {
            target: Vec3::new(200.0, -80.0, 0.0),
            zoom: 0.4,
            ..StageCamera::default()
        };
        let vp = cam.view_proj((400.0, 200.0));
        let b1 = projected_ndc_bounds(vp, &w1, &theme, false).expect("w1 bounds");
        let b2 = projected_ndc_bounds(vp, &w2, &theme, false).expect("w2 bounds");
        assert!(
            aabbs_overlap(b1, b2),
            "projected_ndc_bounds must pad by full outer_pad ({outer_pad}) so close halos overlap under zoom-out: b1={b1:?}, b2={b2:?}"
        );

        // With gap strictly exceeding `2 * outer_pad + 1.0`, the two bounds remain disjoint.
        let w3 = make(3, 120.0 + 2.0 * outer_pad + 1.0);
        let b3 = projected_ndc_bounds(vp, &w3, &theme, false).expect("w3 bounds");
        assert!(
            !aabbs_overlap(b1, b3),
            "slabs separated beyond 2 * outer_pad must stay disjoint: b1={b1:?}, b3={b3:?}"
        );

        // A floating window with floating_shadow=true pads outward by the drop-shadow blur + spread
        // so nearby slabs flush their batch before the shadow draws.
        let mut wf = make(4, 20.0);
        wf.floating = true;
        let bf_off = projected_ndc_bounds(vp, &wf, &theme, false).expect("floating shadow off");
        let bf_on = projected_ndc_bounds(vp, &wf, &theme, true).expect("floating shadow on");
        assert!(bf_on[0] < bf_off[0] && bf_on[1] > bf_off[1]);
        assert!(bf_on[2] < bf_off[2] && bf_on[3] > bf_off[3]);
    }

    #[test]
    fn outset_frame_style_unclamps_focus_border_glow_and_allows_zero_unfocused() {
        let ui = UiDrawList::new(100.0, 80.0);
        let mk = |focused: bool, urgent: bool| WindowDraw {
            id: WindowId(1),
            transform: Transform3D::IDENTITY,
            bounds: Bounds3D::flat(100.0, 80.0),
            clip: None,
            focused,
            urgent,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Ui(&ui),
            overlays: &[],
            glyph_mode: None,
        };

        // Focused uses focus_border_width (up to 8.0), focus_glow_width (up to 12.0),
        // and focus_glow_alpha (0..1) without the old 1.5px ceiling.
        let mut theme = ThemeTokens::dark();
        theme.border_focused = Color::rgba(0.2, 0.6, 1.0, 1.0);
        theme.border_urgent = Color::rgba(1.0, 0.3, 0.2, 1.0);
        theme.border_width = 0.0;
        theme.focus_border_width = 4.5;
        theme.focus_glow_width = 8.0;
        theme.focus_glow_alpha = 0.5;

        let focused = outset_frame_style(&theme, &mk(true, false)).expect("focused style");
        assert!((focused.width - 4.5).abs() < 1e-4);
        assert!((focused.glow_w - 8.0).abs() < 1e-4);
        assert!((focused.glow[3] - 0.5).abs() < 1e-4);

        // Unfocused with border_width == 0.0 returns None (genuinely disables border).
        assert!(outset_frame_style(&theme, &mk(false, false)).is_none());

        // Unfocused honors border_width up to 64.0 (clamped above 64.0).
        theme.border_width = 10.0;
        let unf = outset_frame_style(&theme, &mk(false, false)).expect("unfocused style");
        assert!((unf.width - 10.0).abs() < 1e-4);
        assert_eq!(unf.glow_w, 0.0);
        theme.border_width = 100.0;
        let unf_clamped = outset_frame_style(&theme, &mk(false, false)).expect("clamped");
        assert!((unf_clamped.width - 64.0).abs() < 1e-4);

        // Urgent scales off max(focus_border_width, border_width) and floors glow >= 3.0 when > 0.
        theme.border_width = 1.0;
        theme.focus_border_width = 4.0;
        theme.focus_glow_width = 1.5;
        theme.focus_glow_alpha = 0.2;
        let urgent = outset_frame_style(&theme, &mk(false, true)).expect("urgent style");
        assert!((urgent.width - 4.6).abs() < 1e-4);
        assert!((urgent.glow_w - 3.0).abs() < 1e-4);
        assert!(urgent.glow[3] >= 0.28 - 1e-4);

        // Disabling glow (width == 0 or alpha == 0) disables glow on both focused and urgent.
        theme.focus_glow_width = 0.0;
        let focused_no_glow = outset_frame_style(&theme, &mk(true, false)).expect("focused");
        assert_eq!(focused_no_glow.glow_w, 0.0);
        assert_eq!(focused_no_glow.glow[3], 0.0);
        let urgent_no_glow = outset_frame_style(&theme, &mk(false, true)).expect("urgent");
        assert_eq!(urgent_no_glow.glow_w, 0.0);
        assert_eq!(urgent_no_glow.glow[3], 0.0);

        // Focused with border 0 and glow 0 returns None; urgent still keeps minimum 1.25px border.
        theme.focus_border_width = 0.0;
        theme.border_width = 0.0;
        assert!(outset_frame_style(&theme, &mk(true, false)).is_none());
        let urgent_min = outset_frame_style(&theme, &mk(false, true)).expect("urgent min");
        assert!((urgent_min.width - 1.25).abs() < 1e-4);

        // Clamps extreme/non-finite values safely.
        theme.focus_border_width = 200.0;
        theme.focus_glow_width = 300.0;
        theme.focus_glow_alpha = 2.0;
        let clamped = outset_frame_style(&theme, &mk(true, false)).expect("clamped focus");
        assert!((clamped.width - 64.0).abs() < 1e-4);
        assert!((clamped.glow_w - 128.0).abs() < 1e-4);
        assert!((clamped.glow[3] - 1.0).abs() < 1e-4);
    }

    #[test]
    fn gpu_outset_focus_frame_never_overlaps_slab_content_and_paints_outside() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let mut theme = ThemeTokens::dark();
        theme.radius_md = 0.0;
        theme.border_width = 1.0;
        theme.border_focused = Color::rgba(0.2, 0.5, 1.0, 1.0);
        theme.border_urgent = Color::rgba(1.0, 0.3, 0.2, 1.0);
        comp.set_theme(theme);

        const W: u32 = 240;
        const H: u32 = 160;
        let slab = Transform3D::from_translation(Vec3::new(60.0, -40.0, 0.0));
        let bounds = Bounds3D::flat(120.0, 80.0);
        let clip = ClipBox::from_slab(slab, bounds);
        let mut content_ui = UiDrawList::new(120.0, 80.0);
        content_ui.rects.push(UiRect {
            rect: [0.0, 0.0, 120.0, 80.0],
            fill: [0.1, 0.9, 0.2, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.0,
        });
        let cam = StageCamera {
            target: Vec3::new(W as f32 * 0.5, -(H as f32) * 0.5, 0.0),
            ..StageCamera::default()
        };
        let px_at = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
            let i = ((y * W + x) * 4) as usize;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };

        let render = |comp: &mut StageCompositor, focused: bool, urgent: bool| {
            let windows = [WindowDraw {
                id: WindowId(1),
                transform: slab,
                bounds,
                clip: Some(clip),
                focused,
                urgent,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Ui(&content_ui),
                overlays: &[],
                glyph_mode: None,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera: cam,
                clear_color: [0.0, 0.0, 0.0, 1.0],
                windows: &windows,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            };
            comp.render_to_rgba(&gpu, W, H, &frame)
        };

        // Focused: leftmost content pixel (x=60, local 0.5) stays pure green (zero overlap);
        // exterior pixel (x=59, local -0.5) is blue hairline; halo decays cleanly before x=52.
        let focused_buf = render(&mut comp, true, false);
        let inside_left = px_at(&focused_buf, 60, 80);
        assert!(
            inside_left[1] > 200 && inside_left[2] < 70,
            "outset focus frame must not overlap content pixel 0: got {inside_left:?}"
        );
        let outside_hairline = px_at(&focused_buf, 59, 80);
        assert!(
            outside_hairline[2] > 180 && outside_hairline[0] < 140,
            "outset focus hairline must paint outside slab edge: got {outside_hairline:?}"
        );
        let outside_halo = px_at(&focused_buf, 57, 80);
        assert!(
            outside_halo[2] > 10,
            "outset focus halo should feather softly outside hairline: got {outside_halo:?}"
        );
        let outside_far = px_at(&focused_buf, 52, 80);
        assert!(
            outside_far[0] < 5 && outside_far[1] < 5 && outside_far[2] < 5,
            "outset focus frame must not bleed into neighbor gaps: got {outside_far:?}"
        );

        // Urgent: distinct warm coral hairline outside slab, still zero overlap on content pixel 0.
        let urgent_buf = render(&mut comp, false, true);
        let urgent_inside = px_at(&urgent_buf, 60, 80);
        assert!(
            urgent_inside[1] > 200 && urgent_inside[0] < 70,
            "outset urgent frame must not overlap content pixel 0: got {urgent_inside:?}"
        );
        let urgent_outside = px_at(&urgent_buf, 59, 80);
        assert!(
            urgent_outside[0] > 200 && urgent_outside[2] < 80,
            "outset urgent hairline must paint warm coral outside slab: got {urgent_outside:?}"
        );
    }

    #[test]
    fn gpu_four_strip_outset_frame_matches_single_quad_bit_exact() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

        const W: u32 = 260;
        const H: u32 = 180;
        let ortho_cam = StageCamera {
            target: Vec3::new(W as f32 * 0.5, -(H as f32) * 0.5, 0.0),
            ..StageCamera::default()
        };
        let persp_cam = StageCamera {
            projection: glyph_wm::CameraProjection::Perspective,
            target: Vec3::new(W as f32 * 0.5, -(H as f32) * 0.5, 0.0),
            distance: 420.0,
            yaw: 0.25,
            pitch: -0.15,
            ..StageCamera::default()
        };

        let cases = [
            (
                "sharp-focused-ortho",
                0.0f32,
                true,
                false,
                ortho_cam,
                140.0f32,
                90.0f32,
            ),
            (
                "rounded-focused-ortho",
                8.0,
                true,
                false,
                ortho_cam,
                140.0,
                90.0,
            ),
            (
                "rounded-urgent-ortho",
                8.0,
                false,
                true,
                ortho_cam,
                140.0,
                90.0,
            ),
            (
                "rounded-subtle-ortho",
                6.0,
                false,
                false,
                ortho_cam,
                140.0,
                90.0,
            ),
            (
                "rounded-focused-persp",
                8.0,
                true,
                false,
                persp_cam,
                140.0,
                90.0,
            ),
            (
                "tiny-slab-fallback",
                8.0,
                true,
                false,
                ortho_cam,
                12.0,
                12.0,
            ),
        ];

        for (label, radius, focused, urgent, cam, bw, bh) in cases {
            let mut theme = ThemeTokens::dark();
            theme.radius_md = radius;
            theme.border_width = 1.25;
            theme.border_subtle = Color::rgba(0.45, 0.55, 0.65, 0.75);
            theme.border_focused = Color::rgba(0.25, 0.60, 1.0, 1.0);
            theme.border_urgent = Color::rgba(1.0, 0.30, 0.20, 1.0);
            comp.set_theme(theme);

            let slab = Transform3D::from_translation(Vec3::new(60.0, -45.0, 0.0));
            let bounds = Bounds3D::flat(bw, bh);
            let clip = ClipBox::from_slab(slab, bounds);
            let mut content_ui = UiDrawList::new(bw, bh);
            content_ui.rects.push(UiRect {
                rect: [0.0, 0.0, bw, bh],
                fill: [0.12, 0.22, 0.34, 1.0],
                border: [0.0; 4],
                border_width: 0.0,
                radius,
                corners: 0,
                z: 0.0,
            });
            let windows = [WindowDraw {
                id: WindowId(77),
                transform: slab,
                bounds,
                clip: Some(clip),
                focused,
                urgent,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Ui(&content_ui),
                overlays: &[],
                glyph_mode: None,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera: cam,
                clear_color: [0.04, 0.05, 0.07, 1.0],
                windows: &windows,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            };

            comp.force_single_quad_frame = false;
            let px_strips = comp.render_to_rgba(&gpu, W, H, &frame);
            let shapes_strips = comp.stats().shape_instances;

            comp.force_single_quad_frame = true;
            let px_single = comp.render_to_rgba(&gpu, W, H, &frame);
            let shapes_single = comp.stats().shape_instances;
            comp.force_single_quad_frame = false;

            if bw > 40.0 {
                assert_eq!(
                    shapes_strips,
                    shapes_single + 3,
                    "{label}: expected 4 border strips (+3 over single quad), got {shapes_strips} vs {shapes_single}"
                );
            } else {
                assert_eq!(
                    shapes_strips, shapes_single,
                    "{label}: tiny slab must fall back to 1 quad"
                );
            }
            let mut diff = 0usize;
            let mut max_ch = 0u8;
            let mut sample = Vec::new();
            for (idx, (a, b)) in px_strips
                .as_chunks::<4>()
                .0
                .iter()
                .zip(px_single.as_chunks::<4>().0.iter())
                .enumerate()
            {
                if a != b {
                    diff += 1;
                    for c in 0..4 {
                        max_ch = max_ch.max(a[c].abs_diff(b[c]));
                    }
                    if sample.len() < 8 {
                        sample.push((idx as u32 % W, idx as u32 / W, *a, *b));
                    }
                }
            }
            if radius == 0.0 || bw <= 40.0 {
                assert_eq!(
                    diff, 0,
                    "{label}: 4-strip outset frame differed from single-quad reference on {diff} pixels (max_ch={max_ch}, sample={sample:?})"
                );
            } else if cam.projection == glyph_wm::CameraProjection::Ortho {
                // Curved SDF arcs across shorter strip triangles vs full-slab triangles can differ
                // by at most 1/255 LSB from hardware barycentric interpolation rounding.
                assert!(
                    max_ch <= 1 && diff <= 16,
                    "{label}: 4-strip outset frame drifted beyond 1-LSB rounding (diff={diff}, max_ch={max_ch}, sample={sample:?})"
                );
            } else {
                // Perspective-correct `1/w` interpolation across thin strip triangles vs full-slab
                // triangles can round steep AA ramps by at most 2/255 LSB with zero missing pixels.
                assert!(
                    max_ch <= 2 && diff <= 128,
                    "{label}: 4-strip perspective outset frame drifted beyond 2-LSB rounding (diff={diff}, max_ch={max_ch}, sample={sample:?})"
                );
            }
        }
    }

    #[test]
    fn slab_ui_clip_rect_intersects_content_and_narrow_tilted_slab_clip() {
        let tilted = Transform3D {
            translation: Vec3::new(120.0, -60.0, -30.0),
            rotation: glam::Quat::from_rotation_y(0.35) * glam::Quat::from_rotation_x(-0.2),
            scale: 0.75,
        };
        let content = Rect2D::new(0.0, 28.0, 300.0, 200.0);
        // Narrower slab clip (e.g. Unfurl / slot-clamped 160x140 on a 300x228 slab).
        let narrow_clip = ClipBox::from_slab(tilted, Bounds3D::flat(160.0, 140.0));

        // Region extending past both content and narrow slab clip clamps cleanly to `[20..160, 48..140]`.
        let r = slab_ui_clip_rect(
            tilted,
            content,
            Some(&narrow_clip),
            [20.0, 20.0, 260.0, 170.0],
        )
        .expect("valid intersection");
        assert!((r[0] - 20.0).abs() < 1e-3);
        assert!((r[1] - 48.0).abs() < 1e-3);
        assert!((r[2] - 140.0).abs() < 1e-3);
        assert!((r[3] - 92.0).abs() < 1e-3);

        // Resulting 3D ClipBox admits interior slab points and rejects points outside all 4 edges.
        let sub_clip = slab_sub_clip_box(tilted, 0.0, r);
        let model = slab_model(tilted);
        assert!(sub_clip.contains_world(model.transform_point3(Vec3::new(80.0, 90.0, z::CONTENT))));
        assert!(!sub_clip.contains_world(model.transform_point3(Vec3::new(
            18.0,
            90.0,
            z::CONTENT
        ))));
        assert!(!sub_clip.contains_world(model.transform_point3(Vec3::new(
            162.0,
            90.0,
            z::CONTENT
        ))));
        assert!(!sub_clip.contains_world(model.transform_point3(Vec3::new(
            80.0,
            46.0,
            z::CONTENT
        ))));
        assert!(!sub_clip.contains_world(model.transform_point3(Vec3::new(
            80.0,
            142.0,
            z::CONTENT
        ))));

        // Region lying wholly outside the narrow slab clip returns None.
        assert!(slab_ui_clip_rect(
            tilted,
            content,
            Some(&narrow_clip),
            [170.0, 10.0, 80.0, 60.0]
        )
        .is_none());

        // Degenerate zero-scale clip returns None without NaN.
        let zero_clip = ClipBox::from_slab(
            Transform3D {
                scale: 0.0,
                ..Transform3D::IDENTITY
            },
            Bounds3D::flat(200.0, 200.0),
        );
        assert!(
            slab_ui_clip_rect(tilted, content, Some(&zero_clip), [10.0, 10.0, 50.0, 50.0])
                .is_none()
        );
        assert!(slab_ui_clip_rect(tilted, content, None, [f32::NAN, 0.0, 50.0, 50.0]).is_none());
    }

    #[test]
    fn window_batch_eligible_excludes_clipped_ui_slabs() {
        fn make(list: &UiDrawList) -> WindowDraw<'_> {
            WindowDraw {
                id: WindowId(1),
                transform: Transform3D::IDENTITY,
                bounds: Bounds3D::flat(200.0, 150.0),
                clip: None,
                focused: true,
                urgent: false,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Ui(list),
                overlays: &[],
                glyph_mode: None,
            }
        }
        let mut ui = UiDrawList::new(200.0, 150.0);
        assert!(window_batch_eligible(&make(&ui)));
        ui.clips.push(glyph_ui::UiClipRegion {
            rect: [0.0, 0.0, 100.0, 100.0],
            ..glyph_ui::UiClipRegion::default()
        });
        assert!(!window_batch_eligible(&make(&ui)));
    }
}
