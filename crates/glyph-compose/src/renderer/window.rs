//! How one window is drawn: [`StageCompositor::plan_window`] and its steps, back to front.

use glam::{Mat4, Vec3, Vec4};
use glyph_gpu::gpu::GpuContext;
use glyph_wm::{ClipBox, Rect2D};

use super::terminal::{TermCache, TermView};
use super::{unpack_rgba, AtlasPass, Cmd, Plan, StageCompositor, TextureEncoding};
use crate::batch::{
    clamp_src_rect, hazard_draw_uniform, hazard_overlay, push_ui_rects, slab_model,
    src_rect_coverage, z, CellInstance, DrawUniform, ShapeInstance, StageFont, FLAG_FORCE_OPAQUE,
    FLAG_PREMULTIPLIED, FLAG_TEXTURE_SRGB_VALUES, HAZARD_BAR_HEIGHT_PX, HAZARD_BORDER_PX,
    HAZARD_STRIPE_PERIOD_PX, HAZARD_WASH_ALPHA,
};
use crate::frame::{GlyphRenderMode, SurfaceOverlay, WindowContent, WindowDraw};

/// What every window of a frame is planned with.
pub(super) struct PlanPass {
    pub view_proj: Mat4,
    pub target_srgb: bool,
    /// For windows that don't choose their own.
    pub glyph_mode: GlyphRenderMode,
    /// The coverage atlas as this plan found it (`None`: every glyph is analytic).
    pub atlas: Option<AtlasPass>,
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

/// The window being planned.
struct Slab<'a> {
    w: &'a WindowDraw<'a>,
    /// Slab-local rect below the title bar.
    content: Rect2D,
    /// What each of its draws starts from: transform, clip box and opacity.
    base: DrawUniform,
    /// The draw its own shapes and text share.
    draw: u32,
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
    /// Record everything `w` draws, back to front.
    pub(super) fn plan_window(
        &mut self,
        gpu: &GpuContext,
        plan: &mut Plan,
        pass: &PlanPass,
        w: &WindowDraw<'_>,
    ) {
        let atlas = pass.atlas_for(w.glyph_mode.unwrap_or(pass.glyph_mode));
        let base = pass.uniform(w, w.clip.as_ref());
        let slab = Slab {
            w,
            content: w.content_rect(),
            base,
            draw: plan.push_draw(AtlasPass::sampled_by(atlas, base)),
            atlas,
        };
        self.plan_panel(plan, &slab);
        self.plan_overlays(plan, &slab, OverlayBand::Below, &base);
        self.plan_terminal(gpu, plan, &slab);
        self.plan_texture(plan, &slab);
        self.plan_overlays(plan, &slab, OverlayBand::Above, &base);
        self.plan_slab_text(plan, &slab);
        self.plan_frame(plan, pass, &slab);
        self.plan_kill_warning(plan, &slab);
        self.plan_overlays(plan, &slab, OverlayBand::Popup, &pass.uniform(w, None));
    }

    /// The backing panel, the content's own shapes and the title bar's.
    fn plan_panel(&self, plan: &mut Plan, slab: &Slab<'_>) {
        let (theme, content) = (&self.theme, slab.content);
        let fill = match &slab.w.content {
            WindowContent::Terminal { screen, .. } => unpack_rgba(screen.default_bg | 0xFF00_0000),
            _ => theme.bg_panel.0,
        };
        // A square slab its terminal fills would only paint the same pixels twice.
        let covered = theme.radius_md <= 0.0 && self.font.is_some() && slab.is_all_terminal();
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

    /// Terminal content: the window's cached cells, brought up to date first.
    fn plan_terminal(&mut self, gpu: &GpuContext, plan: &mut Plan, slab: &Slab<'_>) {
        let WindowContent::Terminal {
            screen,
            cell_size,
            cursor_visible,
            selection,
        } = &slab.w.content
        else {
            return;
        };
        let Some(font) = self.font.as_mut() else {
            return;
        };
        let window = slab.w.id;
        let view = TermView {
            screen,
            cell: (cell_size.0.max(0.0), cell_size.1.max(0.0)),
            cursor_visible: *cursor_visible,
            selection: *selection,
            atlas: slab.atlas,
        };
        let cache = self
            .terminals
            .entry(window)
            .or_insert_with(|| TermCache::new(&gpu.device));
        cache.last_used = self.render_index;
        let atlas = self.glyph_cache.as_mut().map(|c| &mut c.atlas);
        if let Some(rows) = cache.update(gpu, &view, font, atlas, &mut self.scratch) {
            self.stats.terminal_uploads += 1;
            self.stats.terminal_rows_rebuilt += rows;
        }
        self.stats.terminal_instances += cache.count + cache.overflow_count;

        let mut grid = slab.base;
        grid.rect = [slab.content.x, slab.content.y, 0.0, 0.0];
        grid.aux = [view.cell.0, view.cell.1, 0.0, 0.0];
        grid.params[1] = z::CONTENT;
        let draw = plan.push_draw(AtlasPass::sampled_by(slab.atlas, grid));
        if slab.atlas.is_none() {
            plan.world.push(Cmd::Terminal { draw, window });
            return;
        }
        plan.world.push(Cmd::TerminalCached { draw, window });
        if cache.overflow_count > 0 {
            plan.world.push(Cmd::TerminalOverflow { draw, window });
        }
    }

    /// Texture content, anchored to the top left of the content rect.
    fn plan_texture(&mut self, plan: &mut Plan, slab: &Slab<'_>) {
        let &WindowContent::Texture {
            texture_id: texture,
            size_px,
            expect_px,
            premultiplied,
            src_rect,
        } = &slab.w.content
        else {
            return;
        };
        let Some(flags) = self.texture_flags(texture, premultiplied) else {
            return;
        };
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
        plan.world.push(Cmd::Quad { draw, texture });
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
        let Some(tex) = self.textures.get(&id) else {
            self.stats.missing_textures += 1;
            log::debug!("glyph-compose: texture {id} not registered");
            return None;
        };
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

    /// Text on the slab: the content's, a placeholder's centred label, and the title bar's.
    fn plan_slab_text(&mut self, plan: &mut Plan, slab: &Slab<'_>) {
        let (color, font_px) = (self.theme.text_primary.0, self.theme.font_px);
        let content = slab.content;
        let text = self.plan_text(plan, slab.draw, slab.atlas, |font, out| {
            match &slab.w.content {
                WindowContent::Ui(list) => {
                    font.push_ui_texts(list, content.x, content.y, z::CONTENT, out);
                }
                WindowContent::Placeholder { label, .. } => {
                    let c = content.center();
                    let width = font.measure(label, font_px).min(content.width);
                    font.push_text(
                        label,
                        c.x - 0.5 * width,
                        c.y - 0.5 * font_px,
                        font_px,
                        color,
                        Some(content.width),
                        z::CONTENT + z::UI_TEXT_BIAS + 0.01,
                        out,
                    );
                }
                WindowContent::Terminal { .. } | WindowContent::Texture { .. } => {}
            }
            if let Some(title) = slab.w.title_bar {
                font.push_ui_texts(title, 0.0, 0.0, z::TITLE, out);
            }
        });
        plan.world.extend(text.into_iter().flatten());
    }

    /// Record the text `fill` lays out: atlas tiles when `atlas` is given, then whatever is left
    /// to draw analytic.
    pub(super) fn plan_text(
        &mut self,
        plan: &mut Plan,
        draw: u32,
        atlas: Option<AtlasPass>,
        fill: impl FnOnce(&mut StageFont, &mut Vec<CellInstance>),
    ) -> [Option<Cmd>; 2] {
        let Some(font) = self.font.as_mut() else {
            return [None, None];
        };
        let (Some(pass), Some(cache)) = (atlas, self.glyph_cache.as_mut()) else {
            return [None, plan.cells(draw, |out| fill(font, out))];
        };
        let raw = &mut self.scratch.raw;
        raw.clear();
        fill(font, raw);
        plan.cached_text(draw, raw, pass.scale, &font.atlas, &mut cache.atlas)
    }

    /// The outset window frame: focus and urgency as a thin non-overlapping hairline outside
    /// `slab.rect()` plus a subtle outer halo, leaving terminal/app content pixels untouched.
    /// An invisible one isn't drawn, so tiled GPUs don't shade discarded fragments.
    fn plan_frame(&self, plan: &mut Plan, pass: &PlanPass, slab: &Slab<'_>) {
        const SHAPE_MODE_OUTSET_FRAME: f32 = 3.0;
        let theme = &self.theme;
        let base_w = if theme.border_width.is_finite() {
            theme.border_width.clamp(0.75, 2.0)
        } else {
            1.0
        };
        let (color, width, glow, glow_w) = if slab.w.urgent {
            let c = theme.border_urgent.0;
            let bw = (base_w * 1.25).clamp(1.25, 1.75);
            (c, bw, [c[0], c[1], c[2], c[3] * 0.28], 3.0_f32)
        } else if slab.w.focused {
            let c = theme.border_focused.0;
            let bw = (base_w * 1.2).clamp(1.15, 1.5);
            let hairline = [c[0], c[1], c[2], (c[3] * 0.92).min(0.92)];
            (hairline, bw, [c[0], c[1], c[2], c[3] * 0.22], 2.75_f32)
        } else {
            let bw = base_w.clamp(0.75, 1.25);
            (theme.border_subtle.0, bw, [0.0; 4], 0.0_f32)
        };
        if color[3] <= 0.0 && glow[3] <= 0.0 {
            return;
        }
        // Expand the slab's clip box outward just enough for the outset hairline + halo + AA
        // fringe so the frame sits cleanly outside content without clipping itself away.
        let pad_world = (width + glow_w + 1.5) * slab.w.transform.scale.abs();
        let clip = slab.w.clip.as_ref().map(|c| expand_clip_box(c, pad_world));
        let mut uniform = pass.uniform(slab.w, clip.as_ref());
        uniform.aux[0] = glow_w;
        let draw = plan.push_draw(uniform);
        let mut border =
            ShapeInstance::new(slab.rect(), glow, color, width, theme.radius_md, z::FRAME);
        border.style[3] = SHAPE_MODE_OUTSET_FRAME;
        let frame = plan.shapes(draw, |out| out.push(border));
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
}
