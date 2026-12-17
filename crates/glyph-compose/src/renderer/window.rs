//! How one window is drawn: [`StageCompositor::plan_window`] and its steps, back to front.

use glam::Mat4;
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
        self.plan_frame(plan, &slab);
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
        plan.cached_text(draw, raw, pass.scale, &mut cache.atlas)
    }

    /// The border: focus and urgency in colour and width. An invisible one isn't drawn, so tiled
    /// GPUs don't shade a full slab of discarded fragments.
    fn plan_frame(&self, plan: &mut Plan, slab: &Slab<'_>) {
        let theme = &self.theme;
        let width = theme.border_width.max(1.0);
        let (color, width) = if slab.w.urgent {
            (theme.border_urgent.0, width * 2.0)
        } else if slab.w.focused {
            (theme.border_focused.0, width * 2.0)
        } else {
            (theme.border_subtle.0, width)
        };
        if color[3] <= 0.0 {
            return;
        }
        let (fill, radius) = ([0.0; 4], theme.radius_md);
        let border = ShapeInstance::new(slab.rect(), fill, color, width, radius, z::FRAME);
        let frame = plan.shapes(slab.draw, |out| out.push(border));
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
