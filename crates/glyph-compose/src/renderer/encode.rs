//! Render-pass command recording (`stage_world` and `stage_hud`) with redundant state-change
//! filtering and inline chunk-draw buffering.

use std::ops::Range;

use glyph_field::{split_at_chunks, GlyphField};
use glyph_gpu::{FieldTargets, GlyphFieldGpu, GROUP_ATLAS, GROUP_FRAME};
use glyph_wm::WindowId;

use super::pipelines::{PipeKey, PipeKind, PipeMode, OVERLAY_KEY};
use super::plan::Cmd;
use super::{StageCompositor, StageTarget};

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

impl StageCompositor {
    #[expect(
        clippy::too_many_arguments,
        reason = "render pass encoder threading slot index, target, unified field target key, pass kind, load op, and timestamps"
    )]
    pub(super) fn encode_pass(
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
        let pipes = self.stage_pipelines.get_format(target.color_format);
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
            .stage_pipelines
            .override_field_pipeline(field_targets)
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
                    let Some(tex) = self.textures.get(*texture) else {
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
                    let Some(tex) = self.textures.get(*texture) else {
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
