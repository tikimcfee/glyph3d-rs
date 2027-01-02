//! CPU-side frame draw-list planning (`Plan`, `Cmd`, HUD layer planning, and UI text runs).

use std::ops::Range;
use std::time::Instant;

use glam::{Mat4, Vec3};
use glyph_field::{GlesDrawUniform, GroupRow, ItemParamsGpu};
use glyph_field_derived::DerivedSlot;
use glyph_gpu::gpu::GpuContext;
use glyph_wm::{CameraProjection, ClipBox, Transform3D, WindowId};

use crate::batch::{
    face_for_ui_style, floor_grid, floor_model, hud_view_proj, push_text_unified_with_scratch,
    push_ui_rects, slab_model, CellInstance, DrawUniform, ShapeInstance, StageFontMetrics,
    SHAPE_MODE_COMET, SHAPE_MODE_EMPTY_GLOW,
};
use crate::frame::{ComposeFrame, HudLayerDraw, WorldEmptySlot};

use super::window::{is_unfocused_tiled, PlanPass, WindowFilter};
use super::{lock_or_recover, StageCompositor};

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

/// One borrowed `UiText` run handed to [`StageCompositor::append_ui_text_runs`].
pub(super) struct UiTextRun<'a> {
    pub text: &'a str,
    pub x: f32,
    pub y: f32,
    pub font_px: f32,
    pub face: glyph_font::Face,
    pub color: [f32; 4],
    pub max_width: Option<f32>,
    pub z: f32,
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
    /// When `Some(range)`, `world[..range.start]` (floor grid + empty-slot glows) draws crisp onto
    /// the main target, `world[range]` (ONLY unfocused tiled panes) renders into `unfocused_fx`'s
    /// transparent offscreen scene for blur/desaturate/dim premultiplied compositing, and
    /// `world[range.end..]` renders crisp foreground panes, popups, drag hint, cursor trails, and
    /// debug overlays on top.
    pub unfocused_fx_range: Option<Range<usize>>,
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
            unfocused_fx_range: None,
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
        self.unfocused_fx_range = None;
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

/// Conservative 2D screen-space bounding box `[min_x, max_x, min_y, max_y]` for a clip-free HUD
/// layer (returns `None` when the layer contains clipped scroll regions).
fn hud_layer_bounds(
    layer: &HudLayerDraw<'_>,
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
    // A shadow reaches its blur past its box, outside the layer's own rect.
    for s in &layer.draw_list.shadows {
        let [x, y, w, h] = s.rect;
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        let pad = s.blur.max(0.0) + 2.0;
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
        let w = metrics.map_or(t.text.len() as f32 * t.font_px, |m| {
            m.measure(&t.text, t.font_px)
        });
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

/// Badge fill/border pair for the zoomed-out world-empty-slot corner pill.
/// Returns `(badge_fill, badge_border)`; branch order and alphas match the
/// inline three-way `hovered`/`active`/else shape.
fn badge_colors(
    slot: &WorldEmptySlot,
    raised: [f32; 4],
    accent: [f32; 4],
    focused: [f32; 4],
    panel: [f32; 4],
    subtle: [f32; 4],
) -> ([f32; 4], [f32; 4]) {
    if slot.hovered {
        (
            [
                raised[0] * 0.6 + accent[0] * 0.4,
                raised[1] * 0.6 + accent[1] * 0.4,
                raised[2] * 0.6 + accent[2] * 0.4,
                0.72,
            ],
            [accent[0], accent[1], accent[2], 0.72],
        )
    } else if slot.active {
        (
            [raised[0], raised[1], raised[2], 0.62],
            [focused[0], focused[1], focused[2], 0.48],
        )
    } else {
        (
            [panel[0], panel[1], panel[2], 0.52],
            [subtle[0], subtle[1], subtle[2], 0.36],
        )
    }
}

impl StageCompositor {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-pass planner threading frame, viewport, scale, sRGB flag, analytic override, and timestamp"
    )]
    pub(super) fn plan(
        &mut self,
        gpu: &GpuContext,
        frame: &ComposeFrame<'_>,
        viewport: (f32, f32),
        scale: f32,
        target_srgb: bool,
        force_analytic: bool,
        now: Instant,
    ) -> Plan {
        self.telemetry.reset_plan_counters();
        let mut plan = self.take_plan();
        let view_proj = frame.camera.view_proj(viewport);
        let atlas = self.glyph_cache.as_ref().filter(|_| !force_analytic);
        let use_unfocused_fx = self.unfocused_fx_enabled()
            && !self.debug_overlay.overdraw
            && frame.windows.iter().any(is_unfocused_tiled);
        let mut pass = PlanPass {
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
            skip_tiled_unfocused_dim: use_unfocused_fx,
        };

        if self.floor_grid
            && self.floor_grid_alpha > 0.001
            && frame.camera.projection == CameraProjection::Perspective
        {
            let mut grid_color = self.floor_grid_color;
            grid_color[3] = (grid_color[3] * self.floor_grid_alpha.clamp(0.0, 1.0)).clamp(0.0, 1.0);
            if grid_color[3] > 0.001 {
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
                if let Some(c) = plan.shapes(d, |out| {
                    out.push(floor_grid(6000.0, 100.0, 2.0, grid_color));
                }) {
                    plan.world.push(c);
                }
            }
        }

        self.plan_world_empty_slots(&mut plan, &pass);

        if use_unfocused_fx {
            let fx_start = plan.world.len();
            self.plan_windows(
                gpu,
                &mut plan,
                &pass,
                frame.windows,
                WindowFilter::UnfocusedTiledOnly,
            );
            let fx_end = plan.world.len();
            if fx_end > fx_start {
                plan.unfocused_fx_range = Some(fx_start..fx_end);
            }
            pass.skip_tiled_unfocused_dim = false;
            self.plan_windows(
                gpu,
                &mut plan,
                &pass,
                frame.windows,
                WindowFilter::ForegroundOnly,
            );
        } else {
            self.plan_windows(gpu, &mut plan, &pass, frame.windows, WindowFilter::All);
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

        self.plan_cursor_trails(&mut plan, &pass);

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

        self.telemetry.stats.draws = plan.draws.len() as u32;
        self.telemetry.stats.shape_instances = plan.shapes.len() as u32;
        self.telemetry.stats.cell_instances =
            (plan.ui_slots.len() + plan.cached_cells.len()) as u32;
        plan
    }

    /// Plan world-space empty content slot frames (`self.world_empty_slots`) ahead of window slabs
    /// so every empty viewport renders a subtle, luminous faded landing frame in Flat, Overview,
    /// and 3D Perspective (brightening on `active` / `hovered`, with a crisp corner tag when
    /// `zoomed_out`).
    fn plan_world_empty_slots(&mut self, plan: &mut Plan, pass: &PlanPass) {
        if self.world_empty_slots.is_empty() {
            return;
        }
        let slots = std::mem::take(&mut self.world_empty_slots);
        let metrics_copy = self.atlas.font_metrics.as_ref().map(|m| m.layout_copy());
        let slot_atlas = pass.atlas_for(pass.glyph_mode);

        for slot in &slots {
            self.plan_one_world_empty_slot(plan, pass, slot, metrics_copy.as_ref(), slot_atlas);
        }

        self.world_empty_slots = slots;
    }

    /// Plan world-space cursor comet trails (`self.cursor_trails`) above every pane and border
    /// with no clip box so streaks glide freely across pane boundaries (`SHAPE_MODE_COMET = 6.0`).
    fn plan_cursor_trails(&self, plan: &mut Plan, pass: &PlanPass) {
        if self.cursor_trails.is_empty() {
            return;
        }
        for trail in &self.cursor_trails {
            let (hw, hh) = trail.head_size;
            if !trail.head_origin.is_finite()
                || !trail.tail_center.is_finite()
                || !hw.is_finite()
                || !hh.is_finite()
                || hw <= 0.0
                || hh <= 0.0
                || !trail.opacity.is_finite()
                || trail.opacity <= 0.001
                || !trail.tail_scale.is_finite()
                || !trail.glow_px.is_finite()
                || !trail.color.iter().all(|c| c.is_finite())
                || trail.color[3] <= 0.001
            {
                continue;
            }
            let z = trail.head_origin.z.max(trail.tail_center.z) + 2.0;
            let origin = Vec3::new(trail.head_origin.x, trail.head_origin.y, z);
            let model = slab_model(Transform3D::from_translation(origin));
            let tail_local = (
                trail.tail_center.x - trail.head_origin.x,
                trail.head_origin.y - trail.tail_center.y,
            );
            let glow_px = trail.glow_px.max(0.0);
            let tail_scale = trail.tail_scale.clamp(0.0, 1.0);
            let pad = hw.max(hh) + glow_px + 2.0;
            let min_x = 0.0_f32.min(tail_local.0) - pad;
            let max_x = hw.max(tail_local.0) + pad;
            let min_y = 0.0_f32.min(tail_local.1) - pad;
            let max_y = hh.max(tail_local.1) + pad;

            let mut u = DrawUniform::new(
                pass.view_proj,
                model,
                None,
                trail.opacity.clamp(0.0, 1.0),
                0.0,
                pass.target_srgb,
            );
            u.rect = [0.0, 0.0, hw, hh];
            u.aux = [tail_local.0, tail_local.1, tail_scale, glow_px];
            let draw = plan.push_draw(u);
            if let Some(cmd) = plan.shapes(draw, |out| {
                let mut s = ShapeInstance::new(
                    [min_x, min_y, max_x - min_x, max_y - min_y],
                    trail.color,
                    [0.0; 4],
                    0.0,
                    0.0,
                    0.0,
                );
                s.style[3] = SHAPE_MODE_COMET;
                out.push(s);
            }) {
                plan.world.push(cmd);
            }
        }
    }

    fn plan_one_world_empty_slot(
        &mut self,
        plan: &mut Plan,
        pass: &PlanPass,
        slot: &WorldEmptySlot,
        metrics: Option<&StageFontMetrics>,
        slot_atlas: Option<AtlasPass>,
    ) {
        const Z_GLOW: f32 = -0.20;
        const Z_TICKS: f32 = -0.18;
        const Z_BADGE: f32 = -0.14;
        const Z_LABEL: f32 = -0.10;

        let (w, h) = slot.size;
        if !slot.origin.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || w < 16.0
            || h < 16.0
            || !slot.opacity.is_finite()
            || slot.opacity <= 0.001
        {
            return;
        }
        let op = slot.opacity.clamp(0.0, 1.0);
        let radius = self.theme.radius_md.clamp(0.0, 0.25 * w.min(h));
        let model = slab_model(Transform3D::from_translation(slot.origin));

        let accent = self.theme.accent.0;
        let focused = self.theme.border_focused.0;
        let subtle = self.theme.border_subtle.0;
        let panel = self.theme.bg_panel.0;
        let raised = self.theme.bg_raised.0;
        let primary = self.theme.text_primary.0;
        let muted = self.theme.text_muted.0;

        let scale_w = if slot.zoomed_out { 1.45_f32 } else { 1.0_f32 };
        let max_inner = (0.22 * w.min(h)).max(1.0);
        let (
            hairline_col,
            glow_col,
            outer_glow,
            inner_glow,
            bw,
            bottom_grad_min,
            top_grad_boost,
            tick_col,
        ) = if slot.hovered {
            (
                [accent[0], accent[1], accent[2], 0.72],
                [accent[0], accent[1], accent[2], 0.24],
                16.0 * scale_w,
                (14.0 * scale_w).min(max_inner),
                1.75 * scale_w,
                0.28_f32,
                0.14_f32,
                [accent[0], accent[1], accent[2], 0.55],
            )
        } else if slot.active {
            (
                [focused[0], focused[1], focused[2], 0.42],
                [focused[0], focused[1], focused[2], 0.13],
                11.0 * scale_w,
                (10.0 * scale_w).min(max_inner),
                1.25 * scale_w,
                0.22_f32,
                0.10_f32,
                [focused[0], focused[1], focused[2], 0.34],
            )
        } else {
            (
                [subtle[0], subtle[1], subtle[2], 0.26],
                [subtle[0], subtle[1], subtle[2], 0.08],
                7.0 * scale_w,
                (7.0 * scale_w).min(max_inner),
                1.0 * scale_w,
                0.18_f32,
                0.06_f32,
                [muted[0], muted[1], muted[2], 0.24],
            )
        };

        let inset = (radius * 0.55).clamp(5.0, 12.0);
        let tick_len = (16.0 * scale_w).min(w * 0.12).min(h * 0.12).max(4.0);
        let tick_t = (1.5 * scale_w).clamp(1.25, 3.0);

        // Optional corner coordinate badge geometry when zoomed out (`Overview` / `3D`).
        #[derive(Clone, Copy)]
        struct BadgeInfo {
            bx: f32,
            by: f32,
            badge_w: f32,
            badge_h: f32,
            pad_x: f32,
            pad_y: f32,
            font_px: f32,
            max_text_w: f32,
        }
        let badge_info = if slot.zoomed_out && !slot.label.is_empty() {
            let font_px = (self.theme.font_px * 1.75).clamp(18.0, 34.0).min(h * 0.25);
            let pad_x = (font_px * 0.45).clamp(8.0, 16.0);
            let pad_y = (font_px * 0.24).clamp(4.0, 10.0);
            let max_text_w = (w - 2.0 * (inset + pad_x + 8.0)).max(0.0);
            let text_w = metrics
                .map_or_else(
                    || {
                        slot.label.chars().count() as f32
                            * font_px
                            * self.theme.char_aspect.max(0.45)
                    },
                    |m| m.measure(&slot.label, font_px),
                )
                .min(max_text_w);
            let badge_w = text_w + 2.0 * pad_x;
            let badge_h = font_px + 2.0 * pad_y;
            let bx = inset + 10.0;
            let by = inset + 10.0;
            (text_w > 2.0 && bx + badge_w + inset <= w && by + badge_h + inset <= h).then_some(
                BadgeInfo {
                    bx,
                    by,
                    badge_w,
                    badge_h,
                    pad_x,
                    pad_y,
                    font_px,
                    max_text_w,
                },
            )
        } else {
            None
        };

        // Draw 1: border-only luminous perimeter glow (`SHAPE_MODE_EMPTY_GLOW = 7.0`) with smooth
        // top-to-bottom vertical gradient and 0 interior fill (pure canvas shows through center).
        let mut glow_u = DrawUniform::new(pass.view_proj, model, None, op, 0.0, pass.target_srgb);
        glow_u.aux = [outer_glow, inner_glow, bottom_grad_min, top_grad_boost];
        let glow_draw = plan.push_draw(glow_u);
        if let Some(cmd) = plan.shapes(glow_draw, |out| {
            let mut s =
                ShapeInstance::new([0.0, 0.0, w, h], glow_col, hairline_col, bw, radius, Z_GLOW);
            s.style[3] = SHAPE_MODE_EMPTY_GLOW;
            out.push(s);
        }) {
            plan.world.push(cmd);
        }

        // Draw 2: subtle L-shaped architectural corner ticks + optional zoomed-out coordinate
        // badge pill.
        let has_ticks = w > 2.0 * (inset + tick_len) + 4.0 && h > 2.0 * (inset + tick_len) + 4.0;
        let base_draw = if has_ticks || badge_info.is_some() {
            let base_u = DrawUniform::new(pass.view_proj, model, None, op, 0.0, pass.target_srgb);
            let d = plan.push_draw(AtlasPass::sampled_by(slot_atlas, base_u));
            if let Some(cmd) = plan.shapes(d, |out| {
                if has_ticks {
                    let v_leg = (tick_len - tick_t).max(1.0);
                    let corner_segs = [
                        // Top-left
                        [inset, inset, tick_len, tick_t],
                        [inset, inset + tick_t, tick_t, v_leg],
                        // Top-right
                        [w - inset - tick_len, inset, tick_len, tick_t],
                        [w - inset - tick_t, inset + tick_t, tick_t, v_leg],
                        // Bottom-left
                        [inset, h - inset - tick_t, tick_len, tick_t],
                        [inset, h - inset - tick_len, tick_t, v_leg],
                        // Bottom-right
                        [w - inset - tick_len, h - inset - tick_t, tick_len, tick_t],
                        [w - inset - tick_t, h - inset - tick_len, tick_t, v_leg],
                    ];
                    for seg in corner_segs {
                        out.push(ShapeInstance::new(
                            seg, tick_col, [0.0; 4], 0.0, 0.0, Z_TICKS,
                        ));
                    }
                }

                if let Some(badge) = badge_info {
                    let (badge_fill, badge_border) =
                        badge_colors(slot, raised, accent, focused, panel, subtle);
                    out.push(ShapeInstance::new(
                        [badge.bx, badge.by, badge.badge_w, badge.badge_h],
                        badge_fill,
                        badge_border,
                        1.0 * scale_w,
                        (radius * 0.75).clamp(4.0, 8.0),
                        Z_BADGE,
                    ));
                }
            }) {
                plan.world.push(cmd);
            }
            Some(d)
        } else {
            None
        };

        // Draw 3: crisp world-space corner label when zoomed out (Overview / 3D).
        if let (Some(metrics), Some(badge), Some(label_draw)) = (metrics, badge_info, base_draw) {
            let label_color = if slot.hovered {
                [primary[0], primary[1], primary[2], 0.96]
            } else if slot.active {
                [primary[0], primary[1], primary[2], 0.84]
            } else {
                [muted[0], muted[1], muted[2], 0.76]
            };
            let group_row = GroupRow::from_trs(
                slot.origin.to_array(),
                [0.0, 0.0, 0.0, 1.0],
                [1.0, 1.0, 1.0],
                [1.0, 1.0, 1.0, op],
            );
            let group_id = plan.push_field_group(group_row);
            let cached_start = plan.cached_cells.len() as u32;
            let field_start = plan.ui_slots.len() as u32;
            let mut gles_spans = Vec::new();
            let run = UiTextRun {
                text: &slot.label,
                x: badge.bx + badge.pad_x,
                y: badge.by + badge.pad_y,
                font_px: badge.font_px,
                face: glyph_font::Face::Regular,
                color: label_color,
                max_width: Some(badge.max_text_w),
                z: Z_LABEL,
            };
            self.append_ui_text_runs(
                plan,
                metrics,
                group_id,
                group_row,
                None,
                slot_atlas,
                std::iter::once(run),
                &mut gles_spans,
            );
            let cached_end = plan.cached_cells.len() as u32;
            let field_end = plan.ui_slots.len() as u32;
            if cached_end > cached_start {
                plan.world.push(Cmd::CellsCached {
                    draw: label_draw,
                    range: cached_start..cached_end,
                });
            }
            if field_end > field_start {
                plan.world.push(Cmd::FieldText {
                    draw: label_draw,
                    range: field_start..field_end,
                    gles_spans,
                });
            }
        }
    }

    fn plan_hud_layers(
        &mut self,
        plan: &mut Plan,
        hud_layers: &[HudLayerDraw<'_>],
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
                let metrics = self.atlas.font_metrics.as_ref();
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
            if let Some(metrics) = self.atlas.font_metrics.as_ref().map(|m| m.layout_copy()) {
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
                            face: face_for_ui_style(t.style),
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

        let metrics_copy = self.atlas.font_metrics.as_ref().map(|m| m.layout_copy());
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
                            face: face_for_ui_style(t.style),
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
                                face: face_for_ui_style(t.style),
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
                run.face,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_ui::{UiDrawList, UiRect};
    use glyph_wm::{LayerSurfaceId, Rect2D};

    #[test]
    fn hud_layer_bounds_expands_for_shadow_blur_beyond_rects() {
        let mut dl = UiDrawList::new(400.0, 300.0);
        dl.rects.push(UiRect {
            rect: [100.0, 100.0, 120.0, 80.0],
            fill: [0.1, 0.1, 0.1, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 6.0,
            corners: 0,
            z: 0.1,
        });
        let without_shadow = hud_layer_bounds(
            &HudLayerDraw {
                layer_id: LayerSurfaceId(1),
                rect: Rect2D {
                    x: 10.0,
                    y: 20.0,
                    width: 400.0,
                    height: 300.0,
                },
                draw_list: &dl,
            },
            None,
        )
        .expect("rect bounds");
        assert!((without_shadow[0] - 108.0).abs() < 0.01);
        assert!((without_shadow[1] - 232.0).abs() < 0.01);

        dl.push_shadow(
            [100.0, 106.0, 120.0, 80.0],
            [0.0, 0.0, 0.0, 0.4],
            6.0,
            24.0,
            0.04,
        );
        let with_shadow = hud_layer_bounds(
            &HudLayerDraw {
                layer_id: LayerSurfaceId(1),
                rect: Rect2D {
                    x: 10.0,
                    y: 20.0,
                    width: 400.0,
                    height: 300.0,
                },
                draw_list: &dl,
            },
            None,
        )
        .expect("shadow bounds");
        // Shadow blur=24 (+2 pad = 26) pushes min_x to 10+100-26=84 and max_y to 20+106+80+26=232.
        assert!((with_shadow[0] - 84.0).abs() < 0.01, "{with_shadow:?}");
        assert!((with_shadow[1] - 256.0).abs() < 0.01, "{with_shadow:?}");
        assert!((with_shadow[3] - 232.0).abs() < 0.01, "{with_shadow:?}");
    }

    #[test]
    fn gpu_plan_floor_grid_alpha_scales_and_skips_draw_at_zero() {
        use crate::batch::SHAPE_MODE_GRID;
        use crate::camera::StageCamera;
        use crate::renderer::OFFSCREEN_FORMAT;
        use glyph_wm::OutputId;

        let gpu = glyph_gpu::gpu::test_device::context();
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        comp.set_floor_grid(true);
        comp.set_floor_grid_color([0.30, 0.35, 0.45, 0.60]);

        let cam = StageCamera {
            projection: CameraProjection::Perspective,
            target: Vec3::new(640.0, -400.0, 0.0),
            yaw: 0.25,
            pitch: -0.25,
            distance: 1800.0,
            ..StageCamera::default()
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.02, 0.02, 0.03, 1.0],
            windows: &[],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };

        // 1. floor_grid_alpha = 0.0 skips floor grid draw completely.
        comp.set_floor_grid_alpha(0.0);
        let plan_zero = comp.plan(
            &gpu,
            &frame,
            (1280.0, 800.0),
            1.0,
            true,
            false,
            Instant::now(),
        );
        assert!(
            plan_zero
                .shapes
                .iter()
                .all(|s| s.style[3] != SHAPE_MODE_GRID),
            "floor_grid_alpha=0 must emit zero floor grid shapes"
        );
        assert!(
            plan_zero.world.is_empty(),
            "floor_grid_alpha=0 with empty scene must emit zero world draws"
        );
        drop(plan_zero);

        // 2. floor_grid_alpha = 0.5 emits 1 floor grid shape with halved alpha.
        comp.set_floor_grid_alpha(0.5);
        let plan_half = comp.plan(
            &gpu,
            &frame,
            (1280.0, 800.0),
            1.0,
            true,
            false,
            Instant::now(),
        );
        let half_grid = plan_half
            .shapes
            .iter()
            .find(|s| s.style[3] == SHAPE_MODE_GRID)
            .expect("floor_grid_alpha=0.5 must emit floor grid");
        assert!(
            (half_grid.fill[3] - 0.30).abs() < 1e-4,
            "expected scaled grid alpha 0.30, got {}",
            half_grid.fill[3]
        );
        drop(plan_half);

        // 3. floor_grid_alpha = 1.0 emits full configured alpha.
        comp.set_floor_grid_alpha(1.0);
        let plan_full = comp.plan(
            &gpu,
            &frame,
            (1280.0, 800.0),
            1.0,
            true,
            false,
            Instant::now(),
        );
        let full_grid = plan_full
            .shapes
            .iter()
            .find(|s| s.style[3] == SHAPE_MODE_GRID)
            .expect("floor_grid_alpha=1.0 must emit floor grid");
        assert!((full_grid.fill[3] - 0.60).abs() < 1e-4);
        drop(plan_full);
    }

    #[test]
    fn gpu_plan_world_empty_slots_emit_valid_world_shapes_and_zoomed_out_labels() {
        use crate::camera::StageCamera;
        use crate::frame::{WindowContent, WindowDraw};
        use crate::renderer::OFFSCREEN_FORMAT;
        use glyph_wm::{Bounds3D, OutputId};

        let gpu = glyph_gpu::gpu::test_device::context();
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        comp.set_floor_grid_alpha(0.0);

        let window = WindowDraw {
            id: WindowId(7),
            transform: Transform3D::from_translation(Vec3::new(8.0, -8.0, 0.0)),
            bounds: Bounds3D::flat(600.0, 400.0),
            clip: None,
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Placeholder {
                color: [0.2, 0.3, 0.4, 1.0],
                label: "",
            },
            overlays: &[],
            glyph_mode: None,
        };
        let ortho_cam = StageCamera {
            projection: CameraProjection::Ortho,
            target: Vec3::new(640.0, -400.0, 0.0),
            zoom: 0.55,
            ..StageCamera::default()
        };
        let persp_cam = StageCamera {
            projection: CameraProjection::Perspective,
            target: Vec3::new(640.0, -400.0, 0.0),
            yaw: 0.28,
            pitch: -0.34,
            distance: 2600.0,
            ..StageCamera::default()
        };

        // Baseline with zero slots.
        let frame_base = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_cam,
            clear_color: [0.02, 0.02, 0.03, 1.0],
            windows: &[window],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let base_plan = comp.plan(
            &gpu,
            &frame_base,
            (1280.0, 800.0),
            1.0,
            true,
            false,
            Instant::now(),
        );
        let base_shapes = base_plan.shapes.len();
        let base_world_cmds = base_plan.world.len();
        drop(base_plan);

        // Stage two world empty slots: one inactive zoomed-out ("2"), one hovered zoomed-out ("1.2").
        comp.set_world_empty_slots(vec![
            WorldEmptySlot {
                workspace_id: 2,
                origin: Vec3::new(8.0, -928.0, 0.0),
                size: (1264.0, 784.0),
                label: "2".to_owned(),
                active: false,
                hovered: false,
                zoomed_out: true,
                opacity: 1.0,
            },
            WorldEmptySlot {
                workspace_id: 3,
                origin: Vec3::new(1408.0, -8.0, 0.0),
                size: (1264.0, 784.0),
                label: "1.2".to_owned(),
                active: false,
                hovered: true,
                zoomed_out: true,
                opacity: 1.0,
            },
        ]);

        for cam in [ortho_cam, persp_cam] {
            let frame = ComposeFrame {
                camera: cam,
                ..frame_base
            };
            let plan = comp.plan(
                &gpu,
                &frame,
                (1280.0, 800.0),
                1.0,
                true,
                false,
                Instant::now(),
            );
            // Empty slots emit border-only glow (`SHAPE_MODE_EMPTY_GLOW`) + subtle corner ticks +
            // zoomed-out badge pill ahead of window slab draws (zero solid interior wash or sheen bands).
            assert!(
                plan.shapes.len() >= base_shapes + 20,
                "{:?}: expected empty slot shapes, got {} vs base {base_shapes}",
                cam.projection,
                plan.shapes.len()
            );
            assert!(plan.world.len() > base_world_cmds);
            // Both zoomed-out slots emit corner label glyphs.
            assert!(
                !plan.ui_slots.is_empty() || !plan.cached_cells.is_empty(),
                "{:?}: zoomed_out empty slots must emit corner label text",
                cam.projection
            );
            // Exactly ONE border-only `SHAPE_MODE_EMPTY_GLOW` draw per empty slot, and hover
            // brightens above inactive slots.
            let slot_glows: Vec<&ShapeInstance> = plan
                .shapes
                .iter()
                .filter(|s| s.style[3] == SHAPE_MODE_EMPTY_GLOW && s.style[2] < 0.0)
                .collect();
            assert_eq!(
                slot_glows.len(),
                2,
                "expected 1 SHAPE_MODE_EMPTY_GLOW instance per empty slot, got {}",
                slot_glows.len()
            );
            // Zero solid full-slot interior wash or top sheen bands (`style[3] == 0.0` covering slot).
            assert!(
                plan.shapes
                    .iter()
                    .all(|s| !(s.style[3] == 0.0 && s.style[2] < 0.0 && s.rect[2] > 400.0)),
                "empty slot must not emit solid interior wash or sheen bands"
            );
            let inactive_alpha = slot_glows[0].border[3];
            let hovered_alpha = slot_glows[1].border[3];
            assert!(
                hovered_alpha > inactive_alpha + 0.2,
                "hovered empty slot border ({hovered_alpha}) must brighten over inactive ({inactive_alpha})"
            );
            // Every emitted empty-slot shape has finite rect/color/style values.
            for s in &plan.shapes {
                assert!(s.rect.iter().all(|v| v.is_finite()));
                assert!(s
                    .fill
                    .iter()
                    .all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
                assert!(s
                    .border
                    .iter()
                    .all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
            }
            drop(plan);
        }

        // Flat (non-zoomed-out) slot omits the world-space corner label while still emitting
        // the rounded landing frame.
        comp.set_world_empty_slots(vec![WorldEmptySlot {
            workspace_id: 1,
            origin: Vec3::new(8.0, -8.0, 0.0),
            size: (1264.0, 784.0),
            label: "1".to_owned(),
            active: true,
            hovered: false,
            zoomed_out: false,
            opacity: 1.0,
        }]);
        let flat_frame = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                projection: CameraProjection::Ortho,
                target: Vec3::new(640.0, -400.0, 0.0),
                zoom: 1.0,
                ..StageCamera::default()
            },
            clear_color: [0.02, 0.02, 0.03, 1.0],
            windows: &[],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let flat_plan = comp.plan(
            &gpu,
            &flat_frame,
            (1280.0, 800.0),
            1.0,
            true,
            false,
            Instant::now(),
        );
        assert!(!flat_plan.shapes.is_empty());
        assert!(
            flat_plan.ui_slots.is_empty() && flat_plan.cached_cells.is_empty(),
            "non-zoomed-out Flat empty slot must omit corner label text"
        );
        drop(flat_plan);
    }
}
