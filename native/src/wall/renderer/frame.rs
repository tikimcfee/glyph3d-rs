//! One frame: `prepare` (cull, interleave terminals, shapes and labels by z, upload)
//! and recording it into a render pass.

use std::ops::Range;

use crate::wall::WorldRect;
use bytemuck::{Pod, Zeroable};
use glam::Vec2;

use crate::wall::camera::WallCamera;
use crate::wall::labels::{pack_label_glyphs, LabelGlyphGpu};
use crate::wall::metrics::sanitize_scale;
use crate::wall::paper::build_paper_uniform;
use crate::wall::shapes::{expand_shape, ShapeFrameUniform, ShapeGpu};

use super::cursor::{cursor_drawn_now, cursor_is_solid_block};
use super::setup::make_shared_bg;
use super::{UploadStats, WallFrame, WallRenderer, WallStyle, WallTarget};

/// `rect` on a `viewport`-sized target as a scissor (`x, y, w, h` px), clamped
/// to the target and rounded outward; `w`/`h` are `0` when it is off the target.
pub(super) fn screen_clip(camera: &WallCamera, viewport: (u32, u32), rect: WorldRect) -> [u32; 4] {
    let a = camera.world_to_screen(Vec2::new(rect.min.x, rect.max.y), viewport);
    let b = camera.world_to_screen(Vec2::new(rect.max.x, rect.min.y), viewport);
    let (vw, vh) = (viewport.0.max(1) as f32, viewport.1.max(1) as f32);
    let x0 = a.x.min(b.x).floor().clamp(0.0, vw);
    let y0 = a.y.min(b.y).floor().clamp(0.0, vh);
    let x1 = a.x.max(b.x).ceil().clamp(0.0, vw);
    let y1 = a.y.max(b.y).ceil().clamp(0.0, vh);
    [x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32]
}

/// Shared per-frame uniform block (`WallFrameUniform` in `wall_cells.wgsl`, 224 B).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct WallFrameUniform {
    view_proj: [[f32; 4]; 4],
    viewport: [f32; 2],
    cell_size: [f32; 2],
    line_a: [f32; 4],
    line_b: [f32; 4],
    border_focused_color: [f32; 4],
    border_unfocused_color: [f32; 4],
    cursor_color: [f32; 4],
    emoji_cell: [u32; 2],
    emoji_cols: u32,
    emoji_rows: u32,
    emoji_layer: [f32; 2],
    greek_px: f32,
    dim_alpha: f32,
    panel_padding: f32,
    panel_border_px: f32,
    border_focused_scale: f32,
    cursor_fill_alpha: f32,
    cursor_border_px: f32,
    target_is_srgb: u32,
    panel_corner_radius_px: f32,
    banded_slug: u32,
}

pub(super) enum DrawRun {
    ShapesOpaque(Range<u32>),
    ShapesBlend(Range<u32>),
    Terminal {
        idx: usize,
        far_lod: bool,
        /// Visible cell row range `[r0..r1)` within `0..rows` for sub-terminal frustum culling.
        row_range: Range<u32>,
        /// The panel on screen (`x, y, w, h` px) the text is clipped to, and the
        /// whole target to restore after; `None` draws unclipped.
        clip: Option<([u32; 4], [u32; 2])>,
    },
    Labels(Range<u32>),
}

fn srgb_channel_to_linear_f64(c: f32) -> f64 {
    let c = f64::from(c.clamp(0.0, 1.0));
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb_to_wgpu_clear_color(rgba: [f32; 4], target_is_srgb: bool) -> wgpu::Color {
    if target_is_srgb {
        wgpu::Color {
            r: srgb_channel_to_linear_f64(rgba[0]),
            g: srgb_channel_to_linear_f64(rgba[1]),
            b: srgb_channel_to_linear_f64(rgba[2]),
            a: f64::from(rgba[3]),
        }
    } else {
        wgpu::Color {
            r: f64::from(rgba[0]),
            g: f64::from(rgba[1]),
            b: f64::from(rgba[2]),
            a: f64::from(rgba[3]),
        }
    }
}

pub(super) fn fold_line_uniforms(style: &WallStyle) -> ([f32; 4], [f32; 4]) {
    // Matches `glyphMaterial.js::foldLines`: font line thickness × user scale,
    // underline shifted by `underline_raise` and clamped inside `[t/2, 1 - t/2]`.
    let t = (style.line_thickness * style.line_thickness_scale).clamp(1e-4, 1.0);
    let half_t = t * 0.5;
    let ul_y = (style.underline_y + style.underline_raise)
        .max(half_t)
        .min(1.0 - half_t);
    let amp = (t * style.curly_amplitude).max(0.0);
    let lower = (ul_y - t).max(half_t);
    let strike_y = style.strike_y.max(half_t).min(1.0 - half_t);
    let line_a = [ul_y, t, strike_y, 0.0];
    let line_b = [lower, lower + 2.0 * t, ul_y.max(amp + half_t), amp];
    (line_a, line_b)
}

impl WallRenderer {
    /// Upload frame uniforms, paper parameters, and any dirty terminal rows,
    /// and sort `frame.terminals` back-to-front by `z`. Call before [`Self::record_into_pass`].
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        viewport: (u32, u32),
        camera: &WallCamera,
        frame: &WallFrame<'_>,
    ) -> UploadStats {
        let _ = self.poll_ready_pipelines();
        let target_is_srgb = self.color_format.is_srgb();
        if let Some(paper_uniform) = frame
            .paper
            .and_then(|p| build_paper_uniform(p, camera, viewport, target_is_srgb))
        {
            queue.write_buffer(&self.paper_buf, 0, bytemuck::bytes_of(&paper_uniform));
            self.draw_paper = true;
        } else {
            self.draw_paper = false;
        }

        let view_proj = camera.view_proj(viewport).to_cols_array_2d();
        let viewport_f = [viewport.0.max(1) as f32, viewport.1.max(1) as f32];

        let terminals = frame.terminals;
        let visible_world = camera
            .visible_world_rect(viewport)
            .expand(4.0 / camera.zoom.max(1e-3));
        let mut stats = UploadStats::default();
        self.last_culled_terminals = 0;
        self.last_far_lod_terminals = 0;
        let mut visible_terminals: Vec<(usize, bool)> = Vec::with_capacity(terminals.len());
        for (i, draw) in terminals.iter().enumerate() {
            let panel_rect = self.panel_world_rect(draw);
            if !panel_rect.intersects(visible_world) {
                self.last_culled_terminals += 1;
                continue;
            }
            let row_px =
                camera.cell_height_px(self.metrics.cell_height * sanitize_scale(draw.scale));
            let far_lod = self.style.show_glyphs_px > 0.0 && row_px < self.style.show_glyphs_px;
            if far_lod {
                self.last_far_lod_terminals += 1;
            }
            stats.terminals_drawn += 1;
            self.sync_terminal(device, queue, draw, far_lod, &mut stats);
            visible_terminals.push((i, far_lod));
        }

        // Expand shapes and labels and interleave with terminals back-to-front by world z.
        // Equal-z tier tie-break: opaque shape (0) -> terminal (1) -> blend shape (2) -> label (3).
        #[derive(Clone, Copy)]
        enum Pending {
            Shape { opaque: bool, raw_idx: usize },
            Terminal { idx: usize, far_lod: bool },
            Label(usize),
        }
        let mut raw_shapes: Vec<ShapeGpu> = Vec::new();
        let mut raw_labels: Vec<LabelGlyphGpu> = Vec::new();
        let mut pending: Vec<(f32, u8, Pending)> =
            Vec::with_capacity(visible_terminals.len() + frame.shapes.len() + frame.labels.len());
        for shape in frame.shapes {
            expand_shape(shape, camera.zoom, |opaque, gpu| {
                let raw_idx = raw_shapes.len();
                let z = gpu.z;
                raw_shapes.push(gpu);
                pending.push((
                    z,
                    if opaque { 0 } else { 2 },
                    Pending::Shape { opaque, raw_idx },
                ));
            });
        }
        for (i, far_lod) in visible_terminals {
            pending.push((terminals[i].z, 1, Pending::Terminal { idx: i, far_lod }));
        }
        let label_family = self.glyphs.family();
        for label in frame.labels {
            pack_label_glyphs(
                self.metrics,
                self.glyphs.atlas_mut(),
                label_family,
                label,
                camera.zoom,
                |gpu| {
                    let raw_idx = raw_labels.len();
                    let z = gpu.z;
                    raw_labels.push(gpu);
                    pending.push((z, 3, Pending::Label(raw_idx)));
                },
            );
        }
        // Flush any newly encoded cell, label, or sparse emoji glyphs to the GPU textures and
        // rebuild the shared bind group if any backing texture grew.
        let glyph_sync = self.glyphs.sync(device, queue);
        if glyph_sync.rebound {
            self.shared_bg = make_shared_bg(
                device,
                &self.shared_bgl,
                &self.frame_buf,
                &self.glyphs,
                &self.emoji_sampler,
            );
        }

        // Write frame uniforms AFTER `glyphs.sync` so `emoji_cols`/`emoji_rows`/`emoji_layer`
        // match the live sparse emoji texture after any growth this frame.
        let (line_a, line_b) = fold_line_uniforms(&self.style);
        let emoji = self.glyphs.emoji_layout();
        let frame_uniform = WallFrameUniform {
            view_proj,
            viewport: viewport_f,
            cell_size: [self.metrics.cell_width, self.metrics.cell_height],
            line_a,
            line_b,
            border_focused_color: self.style.border_focused_color,
            border_unfocused_color: self.style.border_unfocused_color,
            cursor_color: self.style.cursor_color,
            emoji_cell: [emoji.cell_w, emoji.cell_h],
            emoji_cols: emoji.cols,
            emoji_rows: emoji.rows,
            emoji_layer: [emoji.layer_w as f32, emoji.layer_h as f32],
            greek_px: self.style.greek_px,
            dim_alpha: self.style.dim_alpha,
            panel_padding: self.style.panel_padding,
            panel_border_px: self.style.border_width_px,
            border_focused_scale: self.style.border_focused_scale,
            cursor_fill_alpha: self.style.cursor_fill_opacity,
            cursor_border_px: self.style.cursor_border_px,
            target_is_srgb: u32::from(target_is_srgb),
            panel_corner_radius_px: self.style.panel_corner_radius_px,
            banded_slug: 1,
        };
        queue.write_buffer(&self.frame_buf, 0, bytemuck::bytes_of(&frame_uniform));
        pending.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        self.shape_scratch.clear();
        self.shape_scratch.reserve(raw_shapes.len());
        self.label_scratch.clear();
        self.label_scratch.reserve(raw_labels.len());
        self.draw_runs.clear();
        for (_, _, item) in pending {
            match item {
                Pending::Shape { opaque, raw_idx } => {
                    let gpu_idx = self.shape_scratch.len() as u32;
                    self.shape_scratch.push(raw_shapes[raw_idx]);
                    if opaque {
                        if let Some(DrawRun::ShapesOpaque(r)) = self.draw_runs.last_mut() {
                            if r.end == gpu_idx {
                                r.end = gpu_idx + 1;
                                continue;
                            }
                        }
                        self.draw_runs
                            .push(DrawRun::ShapesOpaque(gpu_idx..gpu_idx + 1));
                    } else {
                        if let Some(DrawRun::ShapesBlend(r)) = self.draw_runs.last_mut() {
                            if r.end == gpu_idx {
                                r.end = gpu_idx + 1;
                                continue;
                            }
                        }
                        self.draw_runs
                            .push(DrawRun::ShapesBlend(gpu_idx..gpu_idx + 1));
                    }
                }
                Pending::Terminal { idx, far_lod } => {
                    let draw = &terminals[idx];
                    let screen_rect = self.metrics.terminal_panel_rect(
                        draw.position,
                        draw.screen.cols,
                        draw.screen.rows,
                        self.style.panel_padding,
                        draw.scale,
                    );
                    let clip = draw.frame_size.and_then(|size| {
                        let sw = screen_rect.max.x - screen_rect.min.x;
                        let sh = screen_rect.max.y - screen_rect.min.y;
                        // Only scissor when the wall's frame actually clips the screen grid
                        // (e.g. mid-resize before reflow), avoiding redundant scissor changes.
                        if size.x + 1e-3 >= sw && size.y + 1e-3 >= sh {
                            return None;
                        }
                        let r = WorldRect::new(
                            Vec2::new(screen_rect.min.x, screen_rect.max.y - size.y.max(0.0)),
                            Vec2::new(screen_rect.min.x + size.x.max(0.0), screen_rect.max.y),
                        );
                        Some((
                            screen_clip(camera, viewport, r),
                            [viewport.0.max(1), viewport.1.max(1)],
                        ))
                    });
                    // Sub-terminal row culling against the visible world rect.
                    let rows = u32::from(draw.screen.rows);
                    let row_range = if far_lod || rows == 0 {
                        0..rows
                    } else {
                        let cell_h =
                            (self.metrics.cell_height * sanitize_scale(draw.scale)).max(1e-6);
                        let top_y = draw.position.y;
                        // Row r spans [top_y - (r+1)*cell_h, top_y - r*cell_h].
                        let r0 = ((top_y - visible_world.max.y) / cell_h).floor().max(0.0) as u32;
                        let r1 = ((top_y - visible_world.min.y) / cell_h).ceil().max(0.0) as u32;
                        let r0 = r0.min(rows);
                        let r1 = r1.clamp(r0, rows);
                        r0..r1
                    };
                    self.draw_runs.push(DrawRun::Terminal {
                        idx,
                        far_lod,
                        row_range,
                        clip,
                    });
                }
                Pending::Label(raw_idx) => {
                    let gpu_idx = self.label_scratch.len() as u32;
                    self.label_scratch.push(raw_labels[raw_idx]);
                    if let Some(DrawRun::Labels(r)) = self.draw_runs.last_mut() {
                        if r.end == gpu_idx {
                            r.end = gpu_idx + 1;
                            continue;
                        }
                    }
                    self.draw_runs.push(DrawRun::Labels(gpu_idx..gpu_idx + 1));
                }
            }
        }

        if !self.shape_scratch.is_empty() {
            let shape_frame = ShapeFrameUniform {
                view_proj,
                viewport: viewport_f,
                target_is_srgb: u32::from(target_is_srgb),
                _pad0: 0,
            };
            queue.write_buffer(&self.shape_frame_buf, 0, bytemuck::bytes_of(&shape_frame));
            if self.shape_scratch.len() > self.shapes_cap {
                let new_cap = self.shape_scratch.len().next_power_of_two().max(64);
                self.shapes_buf = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("wall shapes instances"),
                    size: (new_cap * std::mem::size_of::<ShapeGpu>()) as u64,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.shapes_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("wall shapes bg"),
                    layout: &self.shapes_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: self.shape_frame_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: self.shapes_buf.as_entire_binding(),
                        },
                    ],
                });
                self.shapes_cap = new_cap;
            }
            queue.write_buffer(
                &self.shapes_buf,
                0,
                bytemuck::cast_slice(&self.shape_scratch),
            );
        }

        if !self.label_scratch.is_empty() {
            if self.label_scratch.len() > self.labels_cap {
                let new_cap = self.label_scratch.len().next_power_of_two().max(256);
                self.labels_buf = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("wall label glyphs"),
                    size: (new_cap * std::mem::size_of::<LabelGlyphGpu>()) as u64,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.labels_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("wall labels bg"),
                    layout: &self.labels_bgl,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 2,
                        resource: self.labels_buf.as_entire_binding(),
                    }],
                });
                self.labels_cap = new_cap;
            }
            queue.write_buffer(
                &self.labels_buf,
                0,
                bytemuck::cast_slice(&self.label_scratch),
            );
        }
        stats
    }

    /// Record draw calls for the prepared `frame` into an existing render pass.
    /// The pass's colour attachment must match `color_format` and its depth
    /// attachment must be [`WALL_DEPTH_FORMAT`](super::WALL_DEPTH_FORMAT) (reverse-Z, cleared to 0.0).
    pub fn record_into_pass<'a>(&'a self, pass: &mut wgpu::RenderPass<'a>, frame: &WallFrame<'_>) {
        if self.draw_paper {
            pass.set_pipeline(&self.paper_pipeline);
            pass.set_bind_group(0, &self.paper_bg, &[]);
            pass.draw(0..3, 0..1);
        }

        if self.draw_runs.is_empty() {
            return;
        }

        pass.set_index_buffer(self.quad_index_buf.slice(..), wgpu::IndexFormat::Uint16);

        let terminals = frame.terminals;
        let mut shared_bound = false;
        for run in &self.draw_runs {
            match run {
                DrawRun::ShapesOpaque(range) => {
                    let Some(sp) = &self.shape_pipelines else {
                        continue;
                    };
                    pass.set_pipeline(&sp.opaque);
                    pass.set_bind_group(0, &self.shapes_bg, &[]);
                    pass.draw_indexed(0..6, 0, range.clone());
                    shared_bound = false;
                }
                DrawRun::ShapesBlend(range) => {
                    let Some(sp) = &self.shape_pipelines else {
                        continue;
                    };
                    pass.set_pipeline(&sp.blend);
                    pass.set_bind_group(0, &self.shapes_bg, &[]);
                    pass.draw_indexed(0..6, 0, range.clone());
                    shared_bound = false;
                }
                DrawRun::Terminal {
                    idx,
                    far_lod,
                    row_range,
                    clip,
                } => {
                    let Some(cp) = &self.cell_pipelines else {
                        continue;
                    };
                    let draw = &terminals[*idx];
                    let Some(gpu) = self.terminals.get(&draw.id) else {
                        continue;
                    };
                    let cols = u32::from(gpu.cols);
                    let r0 = row_range.start.min(u32::from(gpu.rows));
                    let r1 = row_range.end.min(u32::from(gpu.rows));
                    let cell_start = r0 * cols;
                    let cell_end = r1 * cols;
                    if !shared_bound {
                        pass.set_bind_group(0, &self.shared_bg, &[]);
                        shared_bound = true;
                    }
                    pass.set_bind_group(1, &gpu.bind_group, &[]);

                    pass.set_pipeline(&cp.panel);
                    pass.draw_indexed(0..6, 0, 0..1);

                    if *far_lod {
                        continue;
                    }
                    if let Some(([x, y, w, h], _)) = clip {
                        if *w == 0 || *h == 0 {
                            continue;
                        }
                        pass.set_scissor_rect(*x, *y, *w, *h);
                    }

                    let cursor_drawn = cursor_drawn_now(draw, self.cursor_blink.visible);
                    let cursor_solid = cursor_is_solid_block(draw, self.cursor_blink.visible);

                    if cell_start < cell_end && gpu.has_any_bg {
                        // Narrow fill dispatch to only visible rows that actually have a bg fill.
                        let vis_rows = &gpu.row_has_bg[r0 as usize..r1 as usize];
                        if let Some(first_rel) = vis_rows.iter().position(|&b| b) {
                            let last_rel = vis_rows.iter().rposition(|&b| b).unwrap_or(first_rel);
                            let fill_start = (r0 + first_rel as u32) * cols;
                            let fill_end = (r0 + last_rel as u32 + 1) * cols;
                            pass.set_pipeline(&cp.fill);
                            pass.draw_indexed(0..6, 0, fill_start..fill_end);
                        }
                    }

                    // Focused block cursor draws solid behind ink so the glyph renders
                    // over it in the cell's background colour without washout.
                    if cursor_solid {
                        pass.set_pipeline(&cp.cursor);
                        pass.draw_indexed(0..6, 0, 0..1);
                    }

                    if cell_start < cell_end {
                        pass.set_pipeline(&cp.ink);
                        pass.draw_indexed(0..6, 0, cell_start..cell_end);
                    }

                    // Hollow unfocused, bar, and underline cursors draw above ink
                    // without modifying the glyph underneath.
                    if cursor_drawn && !cursor_solid {
                        pass.set_pipeline(&cp.cursor);
                        pass.draw_indexed(0..6, 0, 0..1);
                    }
                    if let Some((_, [vw, vh])) = clip {
                        pass.set_scissor_rect(0, 0, *vw, *vh);
                    }
                }
                DrawRun::Labels(range) => {
                    let Some(cp) = &self.cell_pipelines else {
                        continue;
                    };
                    pass.set_pipeline(&cp.label);
                    if !shared_bound {
                        pass.set_bind_group(0, &self.shared_bg, &[]);
                        shared_bound = true;
                    }
                    pass.set_bind_group(1, &self.labels_bg, &[]);
                    pass.draw_indexed(0..6, 0, range.clone());
                }
            }
        }
    }

    /// Upload any changed terminal rows, clear `target` to `paper.background`
    /// (or `style.clear_color` when `frame.paper` is `None`) and depth 0.0,
    /// then draw `frame`.
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &WallTarget<'_>,
        camera: &WallCamera,
        frame: &WallFrame<'_>,
    ) -> UploadStats {
        let clear_rgba = frame
            .paper
            .map(|p| p.background)
            .unwrap_or(self.style.clear_color);
        let clear = srgb_to_wgpu_clear_color(clear_rgba, self.color_format.is_srgb());
        self.render_pass_impl(device, queue, encoder, target, camera, frame, Some(clear))
    }

    /// Upload any changed terminal rows and draw `frame` over existing
    /// colour and depth contents (`LoadOp::Load`).
    pub fn render_over(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &WallTarget<'_>,
        camera: &WallCamera,
        frame: &WallFrame<'_>,
    ) -> UploadStats {
        self.render_pass_impl(device, queue, encoder, target, camera, frame, None)
    }

    /// Record a previously-[`Self::prepare`]'d frame into a single clear-and-draw
    /// pass (discarding depth at pass end to avoid TBDR tile-to-DRAM writes),
    /// then invoke `overlay` in the **same** render pass (e.g. UI composite) so
    /// the swapchain never needs a second `LoadOp::Load` pass.
    pub fn record_prepared_with_overlay<'a, 'e>(
        &'a self,
        encoder: &'e mut wgpu::CommandEncoder,
        target: &WallTarget<'e>,
        frame: &WallFrame<'_>,
        overlay: impl FnOnce(&mut wgpu::RenderPass<'e>),
    ) where
        'a: 'e,
    {
        let clear_rgba = frame
            .paper
            .map(|p| p.background)
            .unwrap_or(self.style.clear_color);
        let clear = srgb_to_wgpu_clear_color(clear_rgba, self.color_format.is_srgb());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("wall cells pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target.color_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear),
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
            ..Default::default()
        });
        self.record_into_pass(&mut pass, frame);
        overlay(&mut pass);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal pass helper shared by render and render_over"
    )]
    fn render_pass_impl(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &WallTarget<'_>,
        camera: &WallCamera,
        frame: &WallFrame<'_>,
        clear: Option<wgpu::Color>,
    ) -> UploadStats {
        let stats = self.prepare(device, queue, (target.width, target.height), camera, frame);
        let (color_load, depth_load, depth_store) = match clear {
            Some(c) => (
                wgpu::LoadOp::Clear(c),
                wgpu::LoadOp::Clear(0.0),
                wgpu::StoreOp::Discard,
            ),
            None => (wgpu::LoadOp::Load, wgpu::LoadOp::Load, wgpu::StoreOp::Store),
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("wall cells pass"),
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
                    load: depth_load,
                    store: depth_store,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        self.record_into_pass(&mut pass, frame);
        stats
    }
}
