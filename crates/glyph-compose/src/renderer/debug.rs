//! Debug overlays, the last-plan scene dump and GPU memory accounting.
//!
//! Overlay outlines are plain [`ShapeInstance`] borders (zero fill) recorded as
//! [`Cmd::Overlay`] draws, which the always-on-top overlay pipeline draws after everything else
//! in their pass, so they read through slabs in both ortho and perspective:
//!
//! - `wireframe_bounds`: each slab's bounds (cyan) and content rect (teal);
//! - `hit_boxes`: every `UiHitBox` of window title bars and `Ui` content (amber), and of HUD
//!   layers (magenta);
//! - `clip_boxes`: the six faces of each window's oriented `ClipBox`, recovered in world space
//!   from `world_to_unit.inverse()` (green; a singular box is skipped).
//!
//! Nothing here touches persistent compositor state, so turning every overlay off again
//! renders byte-identical frames.

use glam::{Mat4, Vec3};
use glyph_ui::UiDrawList;
use glyph_wm::ClipBox;

use crate::batch::{hud_view_proj, slab_model, z, DrawUniform, ShapeInstance, FLAG_CLIP};
use crate::frame::{ComposeFrame, WindowContent};

use super::{
    Cmd, ComposeStats, GlyphCacheGpu, GpuMemoryStats, Plan, SceneDrawSlot, SceneDump,
    StageCompositor,
};

const BOUNDS_COLOR: [f32; 4] = [0.15, 0.95, 1.0, 1.0];
const CONTENT_COLOR: [f32; 4] = [0.0, 0.62, 0.55, 1.0];
const HIT_COLOR: [f32; 4] = [1.0, 0.72, 0.1, 1.0];
const HUD_HIT_COLOR: [f32; 4] = [1.0, 0.2, 0.85, 1.0];
const CLIP_COLOR: [f32; 4] = [0.25, 1.0, 0.3, 1.0];
const OUTLINE_PX: f32 = 1.5;

fn outline(rect: [f32; 4], color: [f32; 4], width: f32, z: f32) -> ShapeInstance {
    ShapeInstance::new(rect, [0.0; 4], color, width, 0.0, z)
}

fn push_hit_boxes(
    list: &UiDrawList,
    dx: f32,
    dy: f32,
    color: [f32; 4],
    z: f32,
    out: &mut Vec<ShapeInstance>,
) {
    for hb in &list.hit_boxes {
        let [x, y, w, h] = hb.rect;
        if [x, y, w, h].iter().all(|v| v.is_finite()) && w > 0.0 && h > 0.0 {
            out.push(outline([x + dx, y + dy, w, h], color, OUTLINE_PX, z));
        }
    }
}

/// World-space model matrices (and local sizes) for the six faces of `clip`'s unit cube, each an
/// orthonormal frame so outline widths stay in world units. Empty when the box is singular.
fn clip_box_faces(clip: &ClipBox) -> Vec<(Mat4, f32, f32)> {
    let m = clip.world_to_unit;
    let det = m.determinant();
    if !det.is_finite() || det.abs() < 1e-12 {
        return Vec::new();
    }
    let inv = m.inverse();
    if !inv.is_finite() {
        return Vec::new();
    }
    let corner = |x: f32, y: f32, z: f32| inv.project_point3(Vec3::new(x, y, z));
    // (origin, +u corner, +v corner) per face, in unit-cube coordinates.
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([-1.0, -1.0, -1.0], [1.0, -1.0, -1.0], [-1.0, 1.0, -1.0]),
        ([-1.0, -1.0, 1.0], [1.0, -1.0, 1.0], [-1.0, 1.0, 1.0]),
        ([-1.0, -1.0, -1.0], [-1.0, 1.0, -1.0], [-1.0, -1.0, 1.0]),
        ([1.0, -1.0, -1.0], [1.0, 1.0, -1.0], [1.0, -1.0, 1.0]),
        ([-1.0, -1.0, -1.0], [1.0, -1.0, -1.0], [-1.0, -1.0, 1.0]),
        ([-1.0, 1.0, -1.0], [1.0, 1.0, -1.0], [-1.0, 1.0, 1.0]),
    ];
    faces
        .iter()
        .filter_map(|(o, u, v)| {
            let p0 = corner(o[0], o[1], o[2]);
            let eu = corner(u[0], u[1], u[2]) - p0;
            let ev = corner(v[0], v[1], v[2]) - p0;
            let (lu, lv) = (eu.length(), ev.length());
            if !(p0.is_finite() && lu.is_finite() && lv.is_finite()) || lu < 1e-4 || lv < 1e-4 {
                return None;
            }
            let (du, dv) = (eu / lu, ev / lv);
            let n = du.cross(dv).normalize_or_zero();
            let model = Mat4::from_cols(
                du.extend(0.0),
                dv.extend(0.0),
                n.extend(0.0),
                p0.extend(1.0),
            );
            Some((model, lu, lv))
        })
        .collect()
}

impl StageCompositor {
    /// Record the enabled outline overlays (world and HUD) into `plan`.
    pub(super) fn plan_debug_overlays(
        &self,
        plan: &mut Plan,
        frame: &ComposeFrame<'_>,
        view_proj: Mat4,
        viewport: (f32, f32),
        target_srgb: bool,
    ) {
        let flags = self.debug_overlay;
        if !(flags.wireframe_bounds || flags.hit_boxes || flags.clip_boxes) {
            return;
        }
        for w in frame.windows {
            if flags.wireframe_bounds || flags.hit_boxes {
                let has_window_hits = flags.hit_boxes
                    && (w.title_bar.is_some_and(|t| !t.hit_boxes.is_empty())
                        || matches!(&w.content, WindowContent::Ui(list) if !list.hit_boxes.is_empty()));
                if flags.wireframe_bounds || has_window_hits {
                    let model = slab_model(w.transform);
                    let d = plan.push_draw(DrawUniform::new(
                        view_proj,
                        model,
                        None,
                        1.0,
                        0.0,
                        target_srgb,
                    ));
                    let content = w.content_rect();
                    let cmd = plan.overlay(d, |out| {
                        let zz = z::FRAME + 0.05;
                        if flags.wireframe_bounds {
                            out.push(outline(
                                [0.0, 0.0, w.bounds.width, w.bounds.height],
                                BOUNDS_COLOR,
                                OUTLINE_PX,
                                zz,
                            ));
                            out.push(outline(
                                [content.x, content.y, content.width, content.height],
                                CONTENT_COLOR,
                                1.0,
                                zz,
                            ));
                        }
                        if flags.hit_boxes {
                            if let Some(title) = w.title_bar {
                                push_hit_boxes(title, 0.0, 0.0, HIT_COLOR, zz + 0.01, out);
                            }
                            if let WindowContent::Ui(list) = &w.content {
                                push_hit_boxes(
                                    list,
                                    content.x,
                                    content.y,
                                    HIT_COLOR,
                                    zz + 0.01,
                                    out,
                                );
                            }
                        }
                    });
                    plan.world.extend(cmd);
                }
            }

            if flags.clip_boxes {
                if let Some(clip) = &w.clip {
                    for (face, lu, lv) in clip_box_faces(clip) {
                        let d = plan.push_draw(DrawUniform::new(
                            view_proj,
                            face,
                            None,
                            1.0,
                            0.0,
                            target_srgb,
                        ));
                        let cmd = plan.overlay(d, |out| {
                            out.push(outline([0.0, 0.0, lu, lv], CLIP_COLOR, 2.0, 0.0));
                        });
                        plan.world.extend(cmd);
                    }
                }
            }
        }

        if flags.hit_boxes {
            let hud_vp = hud_view_proj(viewport);
            for layer in frame.hud_layers {
                if layer.draw_list.hit_boxes.is_empty() {
                    continue;
                }
                let model = Mat4::from_translation(Vec3::new(layer.rect.x, layer.rect.y, 0.0));
                let d =
                    plan.push_draw(DrawUniform::new(hud_vp, model, None, 1.0, 0.0, target_srgb));
                let cmd = plan.overlay(d, |out| {
                    push_hit_boxes(layer.draw_list, 0.0, 0.0, HUD_HIT_COLOR, 0.5, out);
                });
                plan.hud.extend(cmd);
            }
        }
    }

    /// Refresh the last-plan dump in place (its slot `Vec` is reused frame to frame).
    pub(super) fn record_scene_dump(
        &mut self,
        plan: &Plan,
        frame: &ComposeFrame<'_>,
        view_proj: Mat4,
        viewport_px: [u32; 2],
    ) {
        let mut dump = self.last_dump.take().unwrap_or_else(|| SceneDump {
            render_index: 0,
            projection: frame.camera.projection,
            viewport_px,
            view_proj: [0.0; 16],
            stats: ComposeStats::default(),
            draws: Vec::new(),
            hud_rects: 0,
            hud_texts: 0,
            hud_hit_boxes: 0,
        });
        dump.render_index = self.render_index;
        dump.projection = frame.camera.projection;
        dump.viewport_px = viewport_px;
        dump.view_proj = view_proj.to_cols_array();
        dump.stats = self.stats;
        dump.draws.clear();
        for (pass, cmds) in [("world", &plan.world), ("hud", &plan.hud)] {
            for cmd in cmds {
                let (kind, draw, texture_id, instance_count) = match cmd {
                    Cmd::Shapes { draw, range } => ("shapes", *draw, None, range.len() as u32),
                    Cmd::FieldText { draw, range, .. } => {
                        ("cells", *draw, None, range.len() as u32)
                    }
                    Cmd::CellsCached { draw, range } => {
                        ("cells_cached", *draw, None, range.len() as u32)
                    }
                    Cmd::Overlay { draw, range } => {
                        ("debug_overlay", *draw, None, range.len() as u32)
                    }
                    Cmd::TerminalFills { draw, window } => (
                        "terminal_fills",
                        *draw,
                        None,
                        self.terminals.get(window).map_or(0, |t| t.fills_count),
                    ),
                    Cmd::TerminalInk { draw, window, .. } => (
                        "terminal",
                        *draw,
                        None,
                        self.terminals.get(window).map_or(0, |t| t.grid_slots),
                    ),
                    Cmd::TerminalCached { draw, window } => (
                        "terminal_cached",
                        *draw,
                        None,
                        self.terminals.get(window).map_or(0, |t| t.cached_count),
                    ),
                    Cmd::TerminalOverflow { draw, window, .. } => (
                        "terminal_overflow",
                        *draw,
                        None,
                        self.terminals.get(window).map_or(0, |t| t.field_non_blank),
                    ),
                    Cmd::Quad { draw, texture } => ("quad", *draw, Some(*texture), 1),
                    Cmd::PopupQuad { draw, texture } => ("popup_quad", *draw, Some(*texture), 1),
                };
                let uniform = plan.draws.get(draw as usize);
                let flags = uniform.map_or(0, DrawUniform::flags);
                dump.draws.push(SceneDrawSlot {
                    pass: pass.to_owned(),
                    kind: kind.to_owned(),
                    draw_slot: draw,
                    z: uniform.map_or(0.0, |u| u.params[1]),
                    flags,
                    has_clip: flags & FLAG_CLIP != 0,
                    texture_id,
                    instance_count,
                });
            }
        }
        let lists = frame.hud_layers.iter().map(|l| l.draw_list);
        dump.hud_rects = lists.clone().map(|l| l.rects.len()).sum();
        dump.hud_texts = lists.clone().map(|l| l.texts.len()).sum();
        dump.hud_hit_boxes = lists.map(|l| l.hit_boxes.len()).sum();
        self.last_dump = Some(dump);
    }

    pub(super) fn compute_memory_stats(&self) -> GpuMemoryStats {
        let mut s = GpuMemoryStats::default();
        for t in self.owned_textures.values() {
            if t.imported {
                s.imported_texture_count += 1;
            } else {
                let bpp = u64::from(t.format.block_copy_size(None).unwrap_or(4));
                s.owned_texture_bytes += u64::from(t.width) * u64::from(t.height) * bpp;
                s.owned_texture_count += 1;
            }
        }
        // Views registered from outside (`register_texture*`) alias memory someone else owns.
        s.imported_texture_count += self
            .textures
            .keys()
            .filter(|id| !self.owned_textures.contains_key(id))
            .count();
        s.terminal_cache_count = self.terminals.len();
        s.terminal_buffer_bytes = self
            .terminals
            .values()
            .map(super::terminal::TermCache::buffer_bytes)
            .sum();
        let ui_field_bytes: u64 = self
            .ui_field_gpu
            .storage()
            .chunks()
            .iter()
            .map(|c| c.buffer.size())
            .sum();
        let desktop_frame_bytes = self
            .desktop_frame
            .as_ref()
            .map_or(0, |f| f.groups_buf.cap + f.clip_boxes_buf.cap);
        let gles_frame_bytes = self.gles_frame.as_ref().map_or(0, |f| f.draw_buf.cap);
        s.frame_buffer_bytes = self.draw_buf.cap
            + self.shape_buf.cap
            + ui_field_bytes
            + desktop_frame_bytes
            + gles_frame_bytes
            + self.cached_cell_buf.cap
            + self
                .glyph_cache
                .as_ref()
                .map_or(0, GlyphCacheGpu::bake_buffer_bytes);
        s.atlas_texture_bytes = self.lock_atlas().gpu_bytes()
            + self
                .glyph_cache
                .as_ref()
                .map_or(0, GlyphCacheGpu::texture_bytes);
        s.total_tracked_bytes = s.owned_texture_bytes
            + s.terminal_buffer_bytes
            + s.frame_buffer_bytes
            + s.atlas_texture_bytes;
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_wm::{Bounds3D, Transform3D};

    #[test]
    fn clip_box_faces_recover_the_slab_volume_and_skip_singular_boxes() {
        let t = Transform3D::from_translation(Vec3::new(30.0, -40.0, 0.0));
        let clip = ClipBox::from_slab(t, Bounds3D::flat(260.0, 160.0));
        let faces = clip_box_faces(&clip);
        assert_eq!(faces.len(), 6);
        // Every face corner lies on the clip box's surface (|unit| == 1 on some axis, <= 1 on all).
        for (model, lu, lv) in &faces {
            for (x, y) in [(0.0, 0.0), (*lu, 0.0), (0.0, *lv), (*lu, *lv)] {
                let world = model.transform_point3(Vec3::new(x, y, 0.0));
                let u = clip.world_to_unit.project_point3(world);
                assert!(u.abs().max_element() <= 1.0 + 1e-3, "{u}");
                assert!((u.abs().max_element() - 1.0).abs() < 1e-3, "{u}");
            }
        }
        // Width/height faces span the slab's 260 x 160 footprint.
        let mut sizes: Vec<(i32, i32)> = faces
            .iter()
            .map(|(_, a, b)| (a.round() as i32, b.round() as i32))
            .collect();
        sizes.sort_unstable();
        assert!(sizes.contains(&(260, 160)), "{sizes:?}");

        let singular = ClipBox {
            world_to_unit: Mat4::ZERO,
        };
        assert!(clip_box_faces(&singular).is_empty());
        let degenerate = ClipBox::from_slab(
            Transform3D {
                scale: 0.0,
                ..Transform3D::IDENTITY
            },
            Bounds3D::flat(10.0, 10.0),
        );
        assert!(clip_box_faces(&degenerate).is_empty());
    }
}
