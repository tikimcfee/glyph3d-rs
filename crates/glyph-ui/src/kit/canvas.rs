//! Audit-safe, clip-stack-safe immediate-mode [`Canvas`] builder for `glyph_ui::kit`.

use crate::draw::{
    clean_color, clean_finite, clip_to_bounds, intersect_rects, safe_border, safe_radius,
    text_y_centered, ScrollViewportMeta, UiClipRegion, UiCustomPass, UiDrawList, UiHitBox, UiRect,
    UiText, UiTextFx,
};
use crate::kit::frame::FrameCtx;
use crate::kit::style::PillStyle;
use crate::layout::clean_non_neg;
use crate::plugin_wire::{
    is_forbidden_hit_id_char, MAX_PLUGIN_CORNER_MASK, MAX_PLUGIN_FONT_PX, MIN_PLUGIN_FONT_PX,
};
use crate::scroll::{paint_scrollbar, ScrollbarGeom, ScrollbarMetrics, SCROLLBAR_WIDTH_PX};
use crate::surface::GrantedCapabilities;
use crate::text_measure::TextStyle;
use crate::theme::{Color, ThemeTokens};

/// Visible alpha cutoff matching `audit.rs`.
const VISIBLE_ALPHA_EPS: f32 = 0.004;

/// Stateful, audit-safe builder for [`UiDrawList`] supporting lossless nested clips, automatic
/// hover tracking, and capability-gated Layer-0 escape hatches (`UiTextFx`, `UiCustomPass`,
/// `ScrollViewportMeta`).
pub struct Canvas<'a> {
    pub dl: UiDrawList,
    pub theme: &'a ThemeTokens,
    hovered: Option<&'a str>,
    caps: GrantedCapabilities,
    clip_stack: Vec<UiClipRegion>,
    alpha_scale: f32,
    pub font_px: f32,
    pub small_px: f32,
    pub tiny_px: f32,
    pub title_px: f32,
}

impl<'a> Canvas<'a> {
    /// Start a new [`Canvas`] at logical `bounds` using `theme` and default capabilities.
    #[must_use]
    pub fn new(bounds: (f32, f32), theme: &'a ThemeTokens) -> Self {
        let w = clean_non_neg(bounds.0);
        let h = clean_non_neg(bounds.1);
        let font_px = if theme.font_px.is_finite() {
            theme.font_px.clamp(10.0, 18.0)
        } else {
            13.0
        };
        Self {
            dl: UiDrawList::with_capacity(w, h, 128, 128, 96),
            theme,
            hovered: None,
            caps: GrantedCapabilities::default(),
            clip_stack: Vec::new(),
            alpha_scale: 1.0,
            font_px,
            small_px: (font_px - 1.0).clamp(9.5, 16.0),
            tiny_px: (font_px - 2.0).clamp(9.0, 14.5),
            title_px: (font_px + 4.0).clamp(15.0, 24.0),
        }
    }

    /// Start a [`Canvas`] initialized from a [`FrameCtx`] (inheriting viewport, theme, hover, and
    /// granted host capabilities).
    #[must_use]
    pub fn from_ctx(ctx: &FrameCtx<'a>) -> Self {
        Self::new(ctx.viewport, ctx.theme)
            .with_hover(ctx.hovered)
            .with_caps(ctx.caps)
    }

    /// Attach the currently hovered hit-box ID so widgets derive hover automatically.
    #[must_use]
    pub const fn with_hover(mut self, hovered: Option<&'a str>) -> Self {
        self.hovered = hovered;
        self
    }

    /// Attach host [`GrantedCapabilities`] for automatic degradation of optional GPU features.
    #[must_use]
    pub const fn with_caps(mut self, caps: GrantedCapabilities) -> Self {
        self.caps = caps;
        self
    }

    /// Whether `hit_id` is currently hovered.
    #[inline]
    #[must_use]
    pub fn is_hovered(&self, hit_id: &str) -> bool {
        self.hovered == Some(hit_id)
    }

    /// Currently hovered hit-box ID, if any.
    #[inline]
    #[must_use]
    pub const fn hovered(&self) -> Option<&'a str> {
        self.hovered
    }

    /// Granted capabilities governing this canvas.
    #[inline]
    #[must_use]
    pub const fn caps(&self) -> &GrantedCapabilities {
        &self.caps
    }

    /// Surface logical `(width, height)`.
    #[inline]
    #[must_use]
    pub const fn bounds(&self) -> (f32, f32) {
        self.dl.size
    }

    /// Active clip bounds if inside [`Self::with_clip`].
    #[inline]
    #[must_use]
    pub fn active_clip_rect(&self) -> Option<[f32; 4]> {
        self.clip_stack.last().map(|c| c.rect)
    }

    /// Execute `body` with all emitted primitive alpha channels scaled multiplicatively by `scale`
    /// (clamped to `0.0..=1.0`), restoring the previous scale on return.
    pub fn with_alpha_scale<R>(&mut self, scale: f32, body: impl FnOnce(&mut Self) -> R) -> R {
        let prev = self.alpha_scale;
        let factor = if scale.is_finite() {
            scale.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.alpha_scale = prev * factor;
        let out = body(self);
        self.alpha_scale = prev;
        out
    }

    #[inline]
    fn scale_rgba(&self, mut rgba: [f32; 4]) -> [f32; 4] {
        if (self.alpha_scale - 1.0).abs() > 1e-4 {
            rgba[3] = (rgba[3] * self.alpha_scale).clamp(0.0, 1.0);
        }
        rgba
    }

    /// Execute `body` inside a hardware-clipped sub-region intersected safely with any enclosing
    /// clip and the surface viewport.
    ///
    /// Lossless nesting: if called inside an outer clip, flushes outer's accumulated primitives
    /// first, renders the intersected inner clip, flushes inner, and resumes a fresh clip chunk
    /// for outer so subsequent siblings never escape clipping.
    pub fn with_clip<R>(
        &mut self,
        rect: [f32; 4],
        rects_cap: usize,
        texts_cap: usize,
        body: impl FnOnce(&mut Canvas<'_>) -> R,
    ) -> Option<R> {
        self.with_clip_meta(rect, rects_cap, texts_cap, None, body)
    }

    /// Clip helper with optional Tier-2 [`ScrollViewportMeta`] attached to the clip region.
    pub(crate) fn with_clip_meta<R>(
        &mut self,
        rect: [f32; 4],
        rects_cap: usize,
        texts_cap: usize,
        scroll_meta: Option<ScrollViewportMeta>,
        body: impl FnOnce(&mut Canvas<'_>) -> R,
    ) -> Option<R> {
        let bounded = clip_to_bounds(rect, self.dl.size)?;
        let effective = match self.clip_stack.last() {
            Some(outer) => intersect_rects(bounded, outer.rect)?,
            None => bounded,
        };

        // Flush accumulated primitives of the enclosing clip (if any) before opening the inner
        // clip so paint order is preserved and siblings emitted after the inner clip resume under
        // the enclosing clip rect.
        if let Some(outer) = self.clip_stack.last_mut() {
            flush_clip_in_place(&mut self.dl, outer);
        }

        self.clip_stack.push(UiClipRegion {
            rect: effective,
            rects: Vec::with_capacity(rects_cap),
            texts: Vec::with_capacity(texts_cap),
            scroll_meta,
            custom_passes: Vec::new(),
        });

        let out = body(self);

        if let Some(finished) = self.clip_stack.pop() {
            push_clip_if_non_empty(&mut self.dl, finished);
        }
        Some(out)
    }

    /// Draw a sanitized rounded rectangle with optional border.
    pub fn boxed(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        border: Color,
        border_width: f32,
        radius: f32,
        z: f32,
    ) -> Option<[f32; 4]> {
        self.outlined_corners(rect, fill, border, border_width, radius, 0, z)
    }

    /// Draw a sanitized rounded rectangle with an explicit corner bitmask (`0` = all corners;
    /// bits `1=BL, 2=BR, 4=TR, 8=TL`).
    #[expect(
        clippy::too_many_arguments,
        reason = "direct primitive builder mirrors UiRect fields cleanly"
    )]
    pub fn outlined_corners(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        border: Color,
        border_width: f32,
        radius: f32,
        corners: u32,
        z: f32,
    ) -> Option<[f32; 4]> {
        if rect.iter().any(|v| !v.is_finite()) || rect[2] <= 0.0 || rect[3] <= 0.0 {
            return None;
        }
        let final_rect = if let Some(clip) = self.clip_stack.last() {
            intersect_rects(rect, clip.rect)?;
            rect
        } else {
            clip_to_bounds(rect, self.dl.size)?
        };

        let fill_clean = self.scale_rgba(clean_color(fill.0));
        let border_clean = self.scale_rgba(clean_color(border.0));
        let bw = safe_border(border_width, final_rect);
        let rad = safe_radius(radius, final_rect);
        let visible =
            fill_clean[3] > VISIBLE_ALPHA_EPS || (bw > 0.0 && border_clean[3] > VISIBLE_ALPHA_EPS);
        if !visible {
            return Some(final_rect);
        }

        let prim = UiRect {
            rect: final_rect,
            fill: fill_clean,
            border: border_clean,
            border_width: bw,
            radius: rad,
            corners: corners & MAX_PLUGIN_CORNER_MASK,
            z: clean_finite(z),
        };
        if let Some(clip) = self.clip_stack.last_mut() {
            clip.rects.push(prim);
        } else {
            self.dl.rects.push(prim);
        }
        Some(final_rect)
    }

    /// Draw a borderless rounded rectangle.
    pub fn flat(&mut self, rect: [f32; 4], fill: Color, radius: f32, z: f32) -> Option<[f32; 4]> {
        self.boxed(rect, fill, Color([0.0; 4]), 0.0, radius, z)
    }

    /// Draw a soft drop shadow under a floating card (automatically skipped when
    /// `!caps.render.shadows`, e.g. e-ink or constrained remote targets).
    ///
    /// When called inside an active [`Self::with_clip`], emits a clipped translucent backdrop rect
    /// inside the active clip region instead of pushing an unclipped [`crate::UiShadow`] so the
    /// shadow never escapes enclosing clips.
    pub fn shadow(&mut self, rect: [f32; 4], color: Color, radius: f32, blur: f32, z: f32) {
        if !self.caps.render.shadows {
            return;
        }
        if let Some(clip) = self.clip_stack.last() {
            if rect.iter().any(|v| !v.is_finite()) || rect[2] <= 0.0 || rect[3] <= 0.0 {
                return;
            }
            let spread = (clean_non_neg(blur) * 0.25).min(8.0);
            let expanded = [
                rect[0] - spread,
                rect[1] - spread,
                rect[2] + spread * 2.0,
                rect[3] + spread * 2.0,
            ];
            let Some(clipped) = intersect_rects(expanded, clip.rect) else {
                return;
            };
            let mut c = clean_color(color.0);
            c[3] *= 0.65;
            let _ = self.flat(clipped, Color(c), clean_non_neg(radius), clean_finite(z));
            return;
        }
        self.dl.push_shadow(
            rect,
            self.scale_rgba(clean_color(color.0)),
            clean_non_neg(radius),
            clean_non_neg(blur),
            clean_finite(z),
        );
    }

    /// Draw single-line monospace text safely fitted to `max_width` so `AuditConfig::strict()`
    /// stays clean.
    pub fn text(
        &mut self,
        pos: [f32; 2],
        text: &str,
        color: Color,
        font_px: f32,
        max_width: f32,
        z: f32,
    ) {
        self.text_inner(pos, text, color, font_px, None, max_width, false, None, z);
    }

    /// Capability-gated styled text helper supporting optional [`TextStyle`], host-authoritative
    /// `ellipsize`, and paint-only [`UiTextFx`].
    ///
    /// Automatically strips `fx` to `None` whenever `!self.caps.render.text_fx.supported`.
    #[expect(
        clippy::too_many_arguments,
        reason = "matches PROTOCOL.md Canvas::text_styled signature"
    )]
    pub fn text_styled(
        &mut self,
        pos: [f32; 2],
        text: &str,
        color: Color,
        style: Option<TextStyle>,
        max_width: f32,
        ellipsize: bool,
        fx: Option<UiTextFx>,
        z: f32,
    ) {
        let font_px = style.map_or(self.font_px, |s| s.font_size_px);
        let sanitized_style = style.map(|mut s| {
            s.font_size_px = sanitize_font_px(s.font_size_px);
            s
        });
        let gated_fx = if self.caps.render.text_fx.supported {
            fx.map(sanitize_text_fx)
        } else {
            None
        };
        self.text_inner(
            pos,
            text,
            color,
            font_px,
            sanitized_style,
            max_width,
            ellipsize,
            gated_fx,
            z,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal shared implementation for text and text_styled"
    )]
    fn text_inner(
        &mut self,
        pos: [f32; 2],
        text: &str,
        color: Color,
        font_px: f32,
        style: Option<TextStyle>,
        max_width: f32,
        ellipsize: bool,
        fx: Option<UiTextFx>,
        z: f32,
    ) {
        if !pos[0].is_finite()
            || !pos[1].is_finite()
            || !font_px.is_finite()
            || !max_width.is_finite()
            || text.is_empty()
            || max_width <= 0.5
            || font_px <= 0.0
        {
            return;
        }
        let color_clean = self.scale_rgba(clean_color(color.0));
        if color_clean[3] <= VISIBLE_ALPHA_EPS {
            return;
        }
        let font_px = sanitize_font_px(font_px);
        let z = clean_finite(z);

        let fitted = self.theme.fit(text, max_width, font_px);
        if fitted.is_empty() {
            return;
        }
        let adv = self
            .theme
            .text_width(&fitted, font_px)
            .min(max_width)
            .max(1e-3);
        let text_rect = [pos[0], pos[1], adv, font_px];

        if let Some(clip) = self.clip_stack.last_mut() {
            if intersect_rects(text_rect, clip.rect).is_none() {
                return;
            }
            clip.texts.push(UiText {
                pos,
                text: fitted.into_owned(),
                color: color_clean,
                font_px,
                max_width: Some(max_width),
                z,
                style,
                ellipsize,
                fx,
            });
            return;
        }

        let (bw, bh) = self.dl.size;
        if pos[0] < 0.0 || pos[1] < 0.0 || pos[1] + font_px > bh + 0.4 {
            return;
        }
        let (final_text, final_max_w) = if pos[0] + adv > bw + 0.4 {
            let avail_w = (bw - pos[0]).max(0.0).min(max_width);
            if avail_w <= 0.5 {
                return;
            }
            let refit = self.theme.fit(text, avail_w, font_px);
            if refit.is_empty() {
                return;
            }
            (refit.into_owned(), avail_w)
        } else {
            (fitted.into_owned(), max_width)
        };

        self.dl.texts.push(UiText {
            pos,
            text: final_text,
            color: color_clean,
            font_px,
            max_width: Some(final_max_w),
            z,
            style,
            ellipsize,
            fx,
        });
    }

    /// Draw centered single-line text inside `rect`.
    pub fn text_centered(
        &mut self,
        rect: [f32; 4],
        label: &str,
        color: Color,
        font_px: f32,
        pad_x: f32,
        z: f32,
    ) {
        let pad = clean_non_neg(pad_x);
        let max_w = (rect[2] - pad * 2.0).max(0.0);
        if max_w <= 1.0 || label.is_empty() {
            return;
        }
        let fitted = self.theme.fit(label, max_w, font_px);
        let tw = self.theme.text_width(&fitted, font_px).min(max_w);
        let x = rect[0] + ((rect[2] - tw) * 0.5).max(pad);
        self.text(
            [x, text_y_centered(rect, font_px)],
            &fitted,
            color,
            font_px,
            max_w,
            z,
        );
    }

    /// Draw right-aligned single-line text within `[pos[0], pos[0] + col_width]`.
    pub fn text_right(
        &mut self,
        pos: [f32; 2],
        col_width: f32,
        label: &str,
        color: Color,
        font_px: f32,
        z: f32,
    ) {
        if col_width <= 1.0 || label.is_empty() {
            return;
        }
        let fitted = self.theme.fit(label, col_width, font_px);
        let tw = self.theme.text_width(&fitted, font_px).min(col_width);
        let x = pos[0] + (col_width - tw).max(0.0);
        self.text([x, pos[1]], &fitted, color, font_px, col_width, z);
    }

    /// Emit a capability-gated sandboxed custom WGSL pass (`UiCustomPass`).
    ///
    /// Respects the active clip stack. When `!self.caps.render.custom_shader.supported`, degrades
    /// deterministically by emitting `pass.fallback_rects` as sanitized SDF [`UiRect`]s.
    pub fn custom_pass(&mut self, mut pass: UiCustomPass) {
        if !self.caps.render.custom_shader.supported {
            for fb in pass.fallback_rects {
                let _ = self.outlined_corners(
                    fb.rect,
                    Color(fb.fill),
                    Color(fb.border),
                    fb.border_width,
                    fb.radius,
                    fb.corners,
                    fb.z,
                );
            }
            return;
        }

        if pass.rect.iter().any(|v| !v.is_finite())
            || pass.rect[2] <= 0.0
            || pass.rect[3] <= 0.0
            || pass.shader_id.0 == 0
        {
            return;
        }
        let Some(final_rect) = (if let Some(clip) = self.clip_stack.last() {
            intersect_rects(pass.rect, clip.rect).map(|_| pass.rect)
        } else {
            clip_to_bounds(pass.rect, self.dl.size)
        }) else {
            return;
        };

        pass.rect = final_rect;
        pass.z = clean_finite(pass.z);
        for row in &mut pass.params {
            for v in row {
                *v = clean_finite(*v);
            }
        }
        for fb in &mut pass.fallback_rects {
            fb.fill = clean_color(fb.fill);
            fb.border = clean_color(fb.border);
            fb.border_width = safe_border(fb.border_width, fb.rect);
            fb.radius = safe_radius(fb.radius, fb.rect);
            fb.corners &= MAX_PLUGIN_CORNER_MASK;
            fb.z = clean_finite(fb.z);
        }

        if let Some(clip) = self.clip_stack.last_mut() {
            clip.custom_passes.push(pass);
        } else {
            self.dl.custom_passes.push(pass);
        }
    }

    /// Draw a pill/button with centered fitted text and optional hit box.
    pub fn pill(
        &mut self,
        rect: [f32; 4],
        hit_id: Option<&str>,
        label: &str,
        font_px: f32,
        style: PillStyle,
        z: f32,
    ) -> Option<[f32; 4]> {
        self.pill_radius(rect, hit_id, label, font_px, style, self.theme.radius_sm, z)
    }

    /// Draw a pill with an explicit corner radius (e.g. full capsule badge or toggle).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors pill() with explicit corner radius"
    )]
    pub fn pill_radius(
        &mut self,
        rect: [f32; 4],
        hit_id: Option<&str>,
        label: &str,
        font_px: f32,
        style: PillStyle,
        radius: f32,
        z: f32,
    ) -> Option<[f32; 4]> {
        let r = self.boxed(
            rect,
            style.fill,
            style.border,
            style.border_width,
            radius,
            z,
        )?;
        self.text_centered(r, label, style.text, font_px, 5.0, z + 0.04);
        if let Some(id) = hit_id {
            self.hit(id, r);
        }
        Some(r)
    }

    /// Register a hit box clipped to the active clip region (if any) and surface bounds.
    pub fn hit(&mut self, id: &str, rect: [f32; 4]) {
        if id.is_empty() || id.chars().any(is_forbidden_hit_id_char) {
            return;
        }
        if let Some(clip) = self.clip_stack.last() {
            self.dl.push_clipped_hit_box(id, rect, clip.rect);
        } else if let Some(bounded) = clip_to_bounds(rect, self.dl.size) {
            self.dl.hit_boxes.push(UiHitBox {
                id: id.to_owned(),
                rect: bounded,
            });
        }
    }

    /// Paint a slim scrollbar thumb for a scrollable viewport.
    ///
    /// Routes through the active clip region when called inside [`Self::with_clip`] (e.g. a
    /// nested `ScrollBox`) so the scrollbar thumb never escapes an enclosing clip.
    pub fn paint_scrollbar(&mut self, viewport: [f32; 4], content_h: f32, view_top: f32, z: f32) {
        let z_clean = clean_finite(z);
        if self.clip_stack.is_empty() {
            let bounds = self.dl.size;
            paint_scrollbar(
                &mut self.dl,
                viewport,
                content_h,
                view_top,
                bounds,
                self.theme,
                z_clean,
            );
            return;
        }
        if !viewport[2].is_finite()
            || !viewport[3].is_finite()
            || viewport[2] <= SCROLLBAR_WIDTH_PX + 4.0
            || viewport[3] < 12.0
        {
            return;
        }
        let metrics = ScrollbarMetrics {
            pad_y: ScrollbarMetrics::STAGE.pad_y.min(viewport[3] * 0.15),
            ..ScrollbarMetrics::STAGE
        };
        let Some(g) =
            ScrollbarGeom::compute(viewport[1], viewport[3], content_h, view_top, metrics)
        else {
            return;
        };
        let thumb_x = viewport[0] + viewport[2] - SCROLLBAR_WIDTH_PX - 2.0;
        let _ = self.flat(
            [thumb_x, g.thumb_y, SCROLLBAR_WIDTH_PX, g.thumb_h],
            self.theme.text_muted.with_alpha(0.42),
            SCROLLBAR_WIDTH_PX * 0.5,
            z_clean,
        );
    }

    /// Flush any open clip regions and return the completed [`UiDrawList`].
    #[must_use]
    pub fn finish(mut self) -> UiDrawList {
        while let Some(clip) = self.clip_stack.pop() {
            push_clip_if_non_empty(&mut self.dl, clip);
        }
        self.dl
    }
}

fn push_clip_if_non_empty(dl: &mut UiDrawList, clip: UiClipRegion) {
    if !clip.rects.is_empty() || !clip.texts.is_empty() || !clip.custom_passes.is_empty() {
        dl.clips.push(clip);
    }
}

fn flush_clip_in_place(dl: &mut UiDrawList, clip: &mut UiClipRegion) {
    if clip.rects.is_empty() && clip.texts.is_empty() && clip.custom_passes.is_empty() {
        return;
    }
    let chunk = UiClipRegion {
        rect: clip.rect,
        rects: std::mem::take(&mut clip.rects),
        texts: std::mem::take(&mut clip.texts),
        scroll_meta: clip.scroll_meta,
        custom_passes: std::mem::take(&mut clip.custom_passes),
    };
    dl.clips.push(chunk);
}

#[inline]
fn sanitize_font_px(px: f32) -> f32 {
    if px.is_finite() {
        px.clamp(MIN_PLUGIN_FONT_PX, MAX_PLUGIN_FONT_PX)
    } else {
        13.0
    }
}

fn sanitize_text_fx(fx: UiTextFx) -> UiTextFx {
    UiTextFx {
        dilate_px: fx
            .dilate_px
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(-0.5, 1.5)),
        softness: fx
            .softness
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.8, 2.0)),
        gamma: fx
            .gamma
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.5, 2.5)),
        offset_px: fx.offset_px.and_then(|[dx, dy]| {
            (dx.is_finite() && dy.is_finite())
                .then_some([dx.clamp(-16.0, 16.0), dy.clamp(-16.0, 16.0)])
        }),
    }
}
