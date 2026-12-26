//! Shared low-level painting primitives and button/badge styles for the Settings window.

use crate::draw::{clean_color, text_y_centered, UiCanvas, UiDrawList};
use crate::layout::clean_non_neg;
use crate::theme::{Color, ThemeTokens};

/// Fill, outline and label colors of one control.
#[derive(Clone, Copy)]
pub(super) struct Look {
    pub(super) fill: Color,
    pub(super) border: Color,
    pub(super) border_width: f32,
    pub(super) text: Color,
}

impl Look {
    pub(super) const fn new(fill: Color, border: Color, border_width: f32, text: Color) -> Self {
        Self {
            fill,
            border,
            border_width,
            text,
        }
    }
}

/// One Settings surface being drawn: shared canvas, theme, and type sizes.
pub(super) struct Painter<'a> {
    pub(super) canvas: UiCanvas,
    pub(super) theme: &'a ThemeTokens,
    pub(super) font_px: f32,
    pub(super) small_px: f32,
    pub(super) tiny_px: f32,
}

impl<'a> Painter<'a> {
    pub(super) fn new(w: f32, h: f32, theme: &'a ThemeTokens) -> Self {
        let font_px = clean_non_neg(theme.font_px).clamp(9.0, 18.0);
        Self {
            canvas: UiCanvas::new(w, h).measuring(theme),
            theme,
            font_px,
            small_px: (font_px - 1.5).clamp(8.5, 15.0),
            tiny_px: (font_px - 2.5).clamp(8.0, 14.0),
        }
    }

    pub(super) fn finish(self) -> UiDrawList {
        self.canvas.finish()
    }

    pub(super) fn begin_clip(&mut self, rect: [f32; 4], est_rows: usize) {
        self.canvas.begin_clip(rect, est_rows * 6, est_rows * 6);
    }

    pub(super) fn end_clip(&mut self) {
        self.canvas.end_clip();
    }

    pub(super) fn clip(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        self.canvas.clip(rect)
    }

    /// A box with a `(color, width)` outline.
    pub(super) fn outlined(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        border: (Color, f32),
        radius: f32,
        z: f32,
    ) {
        self.canvas.outlined_raw(rect, fill, border, radius, z);
    }

    pub(super) fn flat(&mut self, rect: [f32; 4], fill: Color, radius: f32, z: f32) {
        self.canvas.flat_raw(rect, fill, radius, z);
    }

    /// The header or footer bar, rounded only at the window's own `corners`.
    pub(super) fn bar(&mut self, rect: [f32; 4], fill: Color, corners: u32) {
        self.canvas.bar(rect, fill, self.theme, corners);
    }

    pub(super) fn text(
        &mut self,
        pos: [f32; 2],
        text: impl Into<String>,
        color: Color,
        font_px: f32,
        max_width: f32,
        z: f32,
    ) {
        self.canvas.text(pos, text, color, font_px, max_width, z);
    }

    /// Tiny text in the middle of `rect`, at least `margin` narrower than it.
    pub(super) fn centered(
        &mut self,
        rect: [f32; 4],
        text: &str,
        color: Color,
        margin: f32,
        z: f32,
    ) {
        let px = self.tiny_px;
        let x = rect[0] + (rect[2] - self.theme.text_width(text, px)).max(0.0) * 0.5;
        let max_width = (rect[2] - margin).max(0.0);
        self.text(
            [x, text_y_centered(rect, px)],
            text,
            color,
            px,
            max_width,
            z,
        );
    }

    pub(super) fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        self.canvas.hit(id, rect);
    }

    pub(super) fn button(
        &mut self,
        rect: [f32; 4],
        label: &str,
        id: &str,
        look: Look,
        font_px: f32,
        z: f32,
    ) {
        let Some(rect) = self.clip(rect) else {
            return;
        };
        let clean = |c: Color| Color(clean_color(c.0));
        let outline = (clean(look.border), look.border_width);
        self.outlined(rect, clean(look.fill), outline, self.theme.radius_sm, z);
        if rect[2] > 6.0 && !label.is_empty() {
            let pad = ((rect[2] - self.theme.text_width(label, font_px)).max(0.0) * 0.5)
                .max(4.0)
                .min(rect[2] * 0.5);
            let pos = [rect[0] + pad, text_y_centered(rect, font_px)];
            let max_width = (rect[2] - 8.0).max(0.0);
            self.text(pos, label, clean(look.text), font_px, max_width, z + 0.04);
        }
        self.hit(id, rect);
    }

    /// The `Rst` button a changed row shows at its right edge.
    pub(super) fn reset_button(&mut self, rect: [f32; 4], id: &str) {
        let t = self.theme;
        let look = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_muted);
        self.button(rect, "Rst", id, look, self.tiny_px, 0.16);
    }

    /// A small category tag at `pos`; returns its width.
    pub(super) fn badge(&mut self, [x, y]: [f32; 2], label: &str) -> f32 {
        let (t, px) = (self.theme, self.tiny_px);
        let w = self.theme.text_width(label, px) + 10.0;
        if let Some(tag) = self.clip([x, y, w, 16.0]) {
            self.outlined(
                tag,
                t.bg_bar,
                (t.border_subtle.with_alpha(0.6), 1.0),
                3.0,
                0.14,
            );
            let pos = [tag[0] + 5.0, text_y_centered(tag, px)];
            self.text(pos, label, t.text_muted, px, (tag[2] - 6.0).max(0.0), 0.18);
        }
        w
    }
}
