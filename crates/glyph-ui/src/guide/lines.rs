//! Document body line painting and display-column inline link underline/hit-box projection.

use super::layout::BASE_GUIDE_FONT_PX;
use super::painter::Painter;
use crate::display_width::display_width;
use crate::draw::text_y_centered;
use crate::markdown::{GuideDisplayLine, GuideLineKind, WrappedLinkSpan};

impl Painter<'_> {
    fn emit_line_links(&mut self, rect: [f32; 4], font_px: f32, line: &GuideDisplayLine) {
        if line.links.is_empty() {
            return;
        }
        let [text_x, line_y, max_w, line_h] = rect;
        let adv = (font_px * self.content.char_aspect).max(1.0);
        let accent = self.theme.accent.with_alpha(0.75);
        for span in &line.links {
            let idx = self.next_link_idx;
            self.next_link_idx += 1;
            let (col_start, col_len) = link_span_columns(&line.text, span);
            let x0 = text_x + col_start as f32 * adv;
            let raw_w = (col_len as f32 * adv).max(adv);
            let clamped_w = raw_w.min((text_x + max_w - x0).max(0.0));
            if clamped_w <= 1.0 {
                continue;
            }
            if let Some(ul) = self.clip([x0, line_y + line_h - 2.0, clamped_w, 1.0]) {
                self.flat(ul, accent, 0.0, 0.16);
            }
            if let Some(hb) = self.clip([x0, line_y, clamped_w, line_h]) {
                self.hit(format!("guide:link:{idx}"), hb);
            }
        }
    }

    pub(super) fn draw_line(
        &mut self,
        rect: [f32; 4],
        line: &GuideDisplayLine,
        focus_line: Option<u32>,
    ) {
        let (t, heading_px, small_px, tiny_px) = (
            self.theme,
            self.content.font_px,
            self.content.small_px,
            self.content.tiny_px,
        );
        let [x, y, w, h] = rect;
        let is_focused = focus_line.is_some() && line.source_line == focus_line;
        if is_focused {
            if let Some(bg) = self.clip([x, y, w, h]) {
                self.flat(bg, t.bg_selected.with_alpha(0.55), 2.0, 0.07);
            }
            if let Some(bar) = self.clip([x, y, 3.0, h]) {
                self.flat(bar, t.accent, 0.0, 0.11);
            }
        }

        match &line.kind {
            GuideLineKind::Blank => {}
            GuideLineKind::Subheading => {
                self.text(
                    [x, text_y_centered(rect, heading_px)],
                    &line.text,
                    t.accent,
                    heading_px,
                    w,
                    0.12,
                );
                if let Some(u) = self.clip([x, y + h - 2.0, (w * 0.35).min(180.0), 1.0]) {
                    self.flat(u, t.accent.with_alpha(0.35), 0.0, 0.1);
                }
                self.emit_line_links([x, y, w, h], heading_px, line);
            }
            GuideLineKind::Paragraph => {
                self.text(
                    [x, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_primary,
                    small_px,
                    w,
                    0.12,
                );
                self.emit_line_links([x, y, w, h], small_px, line);
            }
            GuideLineKind::Bullet {
                marker,
                indent,
                continuation,
            } => {
                let scale = (heading_px / BASE_GUIDE_FONT_PX).max(0.6);
                let indent_px = (f32::from(*indent) * 14.0 * scale).round();
                let marker_w = (18.0 * scale).round();
                let text_offset = indent_px + marker_w;
                if !continuation {
                    self.text(
                        [x + indent_px + 2.0, text_y_centered(rect, small_px)],
                        marker,
                        t.accent,
                        small_px,
                        (marker_w - 2.0).max(8.0),
                        0.12,
                    );
                }
                let text_w = (w - text_offset).max(0.0);
                self.text(
                    [x + text_offset, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_primary,
                    small_px,
                    text_w,
                    0.12,
                );
                self.emit_line_links([x + text_offset, y, text_w, h], small_px, line);
            }
            GuideLineKind::Code { first, last } => {
                let corners = match (*first, *last) {
                    (true, true) => 0,
                    (true, false) => 4 | 8,
                    (false, true) => 1 | 2,
                    (false, false) => 0,
                };
                if let Some(bg) = self.clip([x, y, w, h]) {
                    let radius = if *first || *last { 4.0 } else { 0.0 };
                    self.flat(bg, t.bg_bar.with_alpha(0.95), radius, 0.08);
                    self.set_last_rect_corners(corners);
                }
                if let Some(stripe) = self.clip([x, y, 3.0, h]) {
                    self.flat(stripe, t.accent.with_alpha(0.65), 0.0, 0.1);
                }
                let text_w = (w - 14.0).max(0.0);
                self.text(
                    [x + 10.0, text_y_centered(rect, tiny_px)],
                    &line.text,
                    t.text_primary,
                    tiny_px,
                    text_w,
                    0.14,
                );
                self.emit_line_links([x + 10.0, y, text_w, h], tiny_px, line);
            }
            GuideLineKind::SourceLine {
                line_no,
                continuation,
            } => {
                let gutter_w = self.content.source_gutter_w.min((w * 0.45).max(24.0));
                if !is_focused {
                    if let Some(gutter) = self.clip([x, y, gutter_w, h]) {
                        self.flat(gutter, t.bg_bar.with_alpha(0.55), 0.0, 0.08);
                    }
                }
                if let Some(div) = self.clip([x + gutter_w, y, 1.0, h]) {
                    self.flat(div, t.border_subtle.with_alpha(0.5), 0.0, 0.1);
                }
                if !continuation {
                    let num = line_no.to_string();
                    let nw = self.text_width(&num, tiny_px);
                    let nx = (x + gutter_w - nw - 6.0).max(x + 2.0);
                    let color = if is_focused { t.accent } else { t.text_muted };
                    self.text(
                        [nx, text_y_centered(rect, tiny_px)],
                        num,
                        color,
                        tiny_px,
                        (gutter_w - 6.0).max(0.0),
                        0.14,
                    );
                }
                let code_x = x + gutter_w + 8.0;
                let code_w = (w - gutter_w - 10.0).max(0.0);
                self.text(
                    [code_x, text_y_centered(rect, tiny_px)],
                    &line.text,
                    t.text_primary,
                    tiny_px,
                    code_w,
                    0.14,
                );
                self.emit_line_links([code_x, y, code_w, h], tiny_px, line);
            }
            GuideLineKind::TableHeader => {
                if let Some(bg) = self.clip([x, y, w, h]) {
                    self.flat(bg, t.bg_raised.with_alpha(0.85), 3.0, 0.08);
                }
                self.text(
                    [x + 8.0, text_y_centered(rect, tiny_px)],
                    &line.text,
                    t.accent,
                    tiny_px,
                    (w - 14.0).max(0.0),
                    0.14,
                );
            }
            GuideLineKind::TableRow { alt, lead } => {
                let alpha = if *alt { 0.38 } else { 0.16 };
                if let Some(bg) = self.clip([x, y, w, h]) {
                    self.flat(bg, t.bg_raised.with_alpha(alpha), 0.0, 0.08);
                }
                let (pad_x, color) = if *lead {
                    (8.0, t.text_primary)
                } else {
                    (16.0, t.text_muted)
                };
                let text_w = (w - pad_x - 6.0).max(0.0);
                self.text(
                    [x + pad_x, text_y_centered(rect, tiny_px)],
                    &line.text,
                    color,
                    tiny_px,
                    text_w,
                    0.14,
                );
                self.emit_line_links([x + pad_x, y, text_w, h], tiny_px, line);
            }
            GuideLineKind::Rule => {
                if let Some(r) = self.clip([x, y + h * 0.5, w, 1.0]) {
                    self.flat(r, t.border_subtle, 0.0, 0.1);
                }
            }
            GuideLineKind::SearchSectionHeader { section_id } => {
                if let Some(bg) = self.clip([x, y + 1.0, w, (h - 2.0).max(4.0)]) {
                    self.outlined(
                        bg,
                        t.bg_selected.with_alpha(0.7),
                        (t.border_focused.with_alpha(0.75), 1.0),
                        t.radius_sm,
                        0.09,
                    );
                    self.text(
                        [bg[0] + 8.0, text_y_centered(bg, tiny_px)],
                        &line.text,
                        t.text_primary,
                        tiny_px,
                        (bg[2] - 16.0).max(0.0),
                        0.15,
                    );
                    self.hit(format!("guide:jump:{section_id}"), bg);
                }
            }
            GuideLineKind::EmptyNotice => {
                self.text(
                    [x + 6.0, text_y_centered(rect, small_px)],
                    &line.text,
                    t.text_muted,
                    small_px,
                    (w - 12.0).max(0.0),
                    0.12,
                );
            }
        }
    }
}

/// Maps a scalar-indexed [`WrappedLinkSpan`] on `line_text` to `(start_col, span_cols)` in
/// monospace display columns, so wide CJK/emoji and multi-scalar clusters align link underlines
/// and hit boxes with the rendered glyphs.
fn link_span_columns(line_text: &str, span: &WrappedLinkSpan) -> (usize, usize) {
    let mut byte_start = line_text.len();
    let mut byte_end = line_text.len();
    let mut total_chars = 0usize;
    for (idx, (byte_idx, _)) in line_text.char_indices().enumerate() {
        if idx == span.char_start {
            byte_start = byte_idx;
        }
        if idx == span.char_end {
            byte_end = byte_idx;
        }
        total_chars = idx + 1;
    }
    if span.char_start >= span.char_end || byte_end < byte_start {
        byte_end = byte_start;
    }
    let extra_start = span.char_start.saturating_sub(total_chars);
    let extra_end = span.char_end.saturating_sub(total_chars);
    let col_start = display_width(&line_text[..byte_start]) + extra_start;
    let col_len =
        display_width(&line_text[byte_start..byte_end]) + extra_end.saturating_sub(extra_start);
    (col_start, col_len)
}
