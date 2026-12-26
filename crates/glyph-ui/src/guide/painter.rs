//! Shared low-level painting primitives and typography metrics for the Stage User Guide / Viewer.

use super::layout::{guide_line_height, guide_source_gutter_width};
use super::model::GuideModel;
use crate::display_width::display_width;
use crate::draw::{text_y_centered, UiCanvas, UiDrawList};
use crate::layout::clean_non_neg;
use crate::markdown::{content_font_sizes, CONTENT_MAX_FONT_PX};
use crate::theme::{Color, ThemeTokens};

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

/// Scaled document content font sizes, line pitch, source gutter width, and glyph aspect ratio.
#[derive(Clone, Copy)]
pub(super) struct ContentTypography {
    pub(super) font_px: f32,
    pub(super) small_px: f32,
    pub(super) tiny_px: f32,
    pub(super) line_h: f32,
    pub(super) source_gutter_w: f32,
    pub(super) char_aspect: f32,
}

impl ContentTypography {
    pub(super) fn from_model(model: &GuideModel, theme: &ThemeTokens) -> Self {
        let (font_px, small_px, tiny_px) =
            content_font_sizes(model.effective_content_font_px(theme.font_px));
        Self {
            font_px,
            small_px,
            tiny_px,
            line_h: guide_line_height(font_px),
            source_gutter_w: guide_source_gutter_width(font_px),
            char_aspect: model.effective_char_aspect(),
        }
    }
}

pub(super) struct Painter<'a> {
    pub(super) canvas: UiCanvas,
    pub(super) theme: &'a ThemeTokens,
    pub(super) font_px: f32,
    pub(super) small_px: f32,
    pub(super) tiny_px: f32,
    pub(super) content: ContentTypography,
    pub(super) next_link_idx: usize,
}

impl<'a> Painter<'a> {
    pub(super) fn new(w: f32, h: f32, model: &GuideModel, theme: &'a ThemeTokens) -> Self {
        let font_px = clean_non_neg(theme.font_px).clamp(9.0, 18.0);
        Self {
            canvas: UiCanvas::new(w, h).measuring(theme),
            theme,
            font_px,
            small_px: (font_px - 1.5).clamp(8.5, 15.0),
            tiny_px: (font_px - 2.5).clamp(8.0, 14.0),
            content: ContentTypography::from_model(model, theme),
            next_link_idx: 0,
        }
    }

    pub(super) fn finish(self) -> UiDrawList {
        self.canvas.finish()
    }

    pub(super) fn begin_clip(&mut self, rect: [f32; 4], est_rows: usize) {
        self.canvas.begin_clip(rect, est_rows * 2, est_rows * 2);
    }

    pub(super) fn end_clip(&mut self) {
        self.canvas.end_clip();
    }

    pub(super) fn set_last_rect_corners(&mut self, corners: u32) {
        self.canvas.set_last_rect_corners(corners);
    }

    pub(super) fn text_width(&self, text: &str, font_px: f32) -> f32 {
        display_width(text) as f32 * font_px * self.content.char_aspect
    }

    pub(super) fn clip(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        self.canvas.clip(rect)
    }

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
        let s = text.into();
        if s.is_empty() || max_width <= 0.0 {
            return;
        }
        self.canvas.text(
            pos,
            s,
            color,
            font_px.clamp(7.0, CONTENT_MAX_FONT_PX),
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
        let outline = (look.border, look.border_width);
        self.outlined(rect, look.fill, outline, self.theme.radius_sm, z);
        if rect[2] > 6.0 && !label.is_empty() {
            let pad = ((rect[2] - self.text_width(label, font_px)).max(0.0) * 0.5)
                .max(4.0)
                .min(rect[2] * 0.5);
            let pos = [rect[0] + pad, text_y_centered(rect, font_px)];
            let max_width = (rect[2] - 8.0).max(0.0);
            self.text(pos, label, look.text, font_px, max_width, z + 0.04);
        }
        self.hit(id, rect);
    }
}
