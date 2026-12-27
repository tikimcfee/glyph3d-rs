//! CPU-side frame draw-list planning (`Plan`, `Cmd`, HUD layer planning, and UI text runs).

use std::ops::Range;
use std::time::Instant;

use glam::{Mat4, Vec3};
use glyph_field::{GlesDrawUniform, GroupRow, ItemParamsGpu};
use glyph_field_derived::DerivedSlot;
use glyph_gpu::gpu::GpuContext;
use glyph_wm::{CameraProjection, ClipBox, WindowId};

use crate::batch::{
    floor_grid, floor_model, hud_view_proj, push_text_unified_with_scratch, push_ui_rects,
    CellInstance, DrawUniform, ShapeInstance, StageFontMetrics,
};
use crate::frame::{ComposeFrame, HudLayerDraw};

use super::window::PlanPass;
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

        self.telemetry.stats.draws = plan.draws.len() as u32;
        self.telemetry.stats.shape_instances = plan.shapes.len() as u32;
        self.telemetry.stats.cell_instances =
            (plan.ui_slots.len() + plan.cached_cells.len()) as u32;
        plan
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
}
