//! What the dock's sections are painted with: the draw list, the theme, the content column and
//! a cursor that moves down it.

use super::{DockSide, DockSidebarModel, DockTab, DOCK_RESIZE_EDGE_PX};
use crate::draw::{intersect_rects, text_y_centered, UiCanvas};
use crate::layout::clean_non_neg;
use crate::theme::{Color, ThemeTokens};

/// Space between two sections.
pub(super) const SECTION_GAP: f32 = 8.0;
/// Height of a one-line bar: the notice, the footer and a workspace pill.
pub(super) const BAR_H: f32 = 22.0;

/// The colours of one control.
#[derive(Clone, Copy)]
pub(super) struct Ink {
    pub fill: Color,
    pub border: Color,
    pub text: Color,
}

/// How a box is drawn.
#[derive(Clone, Copy)]
pub(super) struct BoxStyle {
    pub fill: Color,
    pub border: Color,
    pub border_width: f32,
    pub radius: f32,
    pub z: f32,
}

impl BoxStyle {
    /// A box without a border.
    pub fn flat(fill: Color, radius: f32, z: f32) -> Self {
        Self {
            fill,
            border: Color([0.0; 4]),
            border_width: 0.0,
            radius,
            z,
        }
    }
}

/// How a run of text is drawn.
#[derive(Clone, Copy)]
pub(super) struct TextStyle {
    pub px: f32,
    pub color: Color,
    pub z: f32,
}

pub(super) struct Painter<'a> {
    pub canvas: UiCanvas,
    pub model: &'a DockSidebarModel,
    pub theme: &'a ThemeTokens,
    /// The surface's size. Every box is clipped to it.
    pub bounds: (f32, f32),
    /// The content column, clear of the resize edge.
    pub x: f32,
    pub w: f32,
    /// Top of whatever is painted next, and the bottom that sections stay above.
    pub y: f32,
    pub max_y: f32,
    /// Top of the footer, on a dock tall enough to have one.
    pub footer_y: Option<f32>,
    pub resize_w: f32,
    /// The theme's own size: a quiet row's title and a machine's name.
    pub body_px: f32,
    pub small_px: f32,
    pub caption_px: f32,
    pub caption_h: f32,
    /// Active hardware-clipped scroll viewport, used to cull off-viewport child draws cleanly.
    clip_vp: Option<[f32; 4]>,
    /// Multiplier applied to shape and text alpha during animated row/section reveals (`1.0` at rest).
    alpha_mul: f32,
    /// Suppresses hit-box registration while painting exiting or nearly-collapsed rows.
    suppress_hits: bool,
}

impl<'a> Painter<'a> {
    pub fn new(model: &'a DockSidebarModel, size: (f32, f32), theme: &'a ThemeTokens) -> Self {
        let w = clean_non_neg(size.0);
        let h = clean_non_neg(size.1);
        let spacing = clean_non_neg(theme.spacing);
        let pad_x = spacing.clamp(6.0, 12.0).min(w * 0.12);
        let pad_y = spacing.clamp(6.0, 10.0).min(h * 0.1);

        let resize_w = DOCK_RESIZE_EDGE_PX.min(w * 0.2);
        let (x, right) = match model.side {
            DockSide::Left => (pad_x, w - pad_x - resize_w * 0.5),
            DockSide::Right => ((pad_x + resize_w * 0.5).min(w), w - pad_x),
        };

        let has_footer = h >= 140.0;
        let footer_room = if has_footer { BAR_H + 6.0 } else { 0.0 };
        let font_px = clean_non_neg(theme.font_px).clamp(9.0, 24.0);
        let caption_px = (font_px - 2.5).max(8.0);
        let (rects_cap, texts_cap, hits_cap) = match model.active_tab {
            DockTab::Workspace => {
                let visible_rows = ((h / 24.0) as usize).min(
                    model
                        .surfaces
                        .len()
                        .saturating_add(model.hidden_terminals.len()),
                );
                let ws_n = model.workspaces.len();
                (
                    (20 + ws_n + visible_rows * 3).min(256),
                    (20 + ws_n + visible_rows * 4).min(256),
                    (14 + ws_n + visible_rows * 3).min(192),
                )
            }
            DockTab::Apps => {
                let n = model.live_apps.len().min((h / 48.0) as usize + 1);
                (16 + n * 5, 16 + n * 5, 10 + n * 3)
            }
        };
        Self {
            canvas: UiCanvas::with_capacity(w, h, rects_cap, texts_cap, hits_cap).measuring(theme),
            model,
            theme,
            bounds: (w, h),
            x,
            w: (right.max(x) - x).max(0.0),
            y: pad_y,
            max_y: (h - pad_y - footer_room).max(pad_y),
            footer_y: has_footer.then(|| (h - pad_y - BAR_H).max(0.0)),
            resize_w,
            body_px: font_px,
            small_px: (font_px - 1.5).max(8.0),
            caption_px,
            caption_h: caption_px + 4.0,
            clip_vp: None,
            alpha_mul: 1.0,
            suppress_hits: false,
        }
    }

    /// Set temporary alpha scaling and hit-box suppression for an animated reveal block.
    pub fn set_reveal_paint(&mut self, alpha_mul: f32, suppress_hits: bool) {
        self.alpha_mul = if alpha_mul.is_finite() {
            alpha_mul.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.suppress_hits = suppress_hits;
    }

    /// Restore resting paint state (`alpha_mul = 1.0`, hit boxes active).
    pub fn clear_reveal_paint(&mut self) {
        self.alpha_mul = 1.0;
        self.suppress_hits = false;
    }

    /// Open a hardware-clipped scroll viewport so subsequent boxes/texts route into `UiClipRegion`
    /// and hit boxes are clipped strictly to `rect`.
    pub fn begin_clip(&mut self, rect: [f32; 4], est_rows: usize) {
        self.clip_vp = Some(rect);
        self.canvas.begin_clip(rect, est_rows * 4, est_rows * 4);
    }

    /// Finish the active scroll viewport and push it to `dl.clips` when non-empty.
    pub fn end_clip(&mut self) {
        self.clip_vp = None;
        self.canvas.end_clip();
    }

    /// Clip `rect` against canvas bounds when unclipped, or preserve full widget geometry inside
    /// an active [`UiClipRegion`] while culling rects completely outside the clip viewport.
    pub fn clip_rect(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        let r = self.canvas.clip(rect)?;
        if let Some(vp) = self.clip_vp {
            intersect_rects(r, vp)?;
        }
        Some(r)
    }

    /// Draw a box and return its rect, or `None` when empty/out of bounds.
    pub fn boxed(&mut self, rect: [f32; 4], style: BoxStyle) -> Option<[f32; 4]> {
        if let Some(vp) = self.clip_vp {
            intersect_rects(rect, vp)?;
        }
        let mut fill = style.fill;
        let mut border = style.border;
        if self.alpha_mul < 1.0 {
            fill = fill.with_alpha(fill.0[3] * self.alpha_mul);
            border = border.with_alpha(border.0[3] * self.alpha_mul);
        }
        self.canvas.boxed(
            rect,
            fill,
            (border, style.border_width),
            style.radius,
            style.z,
        )
    }

    pub fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        if !self.suppress_hits {
            self.canvas.hit(id, rect);
        }
    }

    pub fn text(
        &mut self,
        text: impl Into<String>,
        pos: [f32; 2],
        max_width: f32,
        style: TextStyle,
    ) {
        let text: String = text.into();
        if text.is_empty() {
            return;
        }
        if let Some(vp) = self.clip_vp {
            let adv = self.theme.text_width(&text, style.px);
            let box_w = if max_width > 0.0 {
                adv.min(max_width)
            } else {
                adv
            };
            let text_rect = [pos[0], pos[1], box_w.max(1e-3), style.px];
            if intersect_rects(text_rect, vp).is_none() {
                return;
            }
        }
        let color = if self.alpha_mul < 1.0 {
            style.color.with_alpha(style.color.0[3] * self.alpha_mul)
        } else {
            style.color
        };
        self.canvas
            .text(pos, text, color, style.px, max_width, style.z);
    }

    /// Text at `x`, centered vertically in `rect`.
    pub fn text_in(
        &mut self,
        text: impl Into<String>,
        x: f32,
        rect: [f32; 4],
        max_width: f32,
        style: TextStyle,
    ) {
        let pos = [x, text_y_centered(rect, style.px)];
        self.text(text, pos, max_width, style);
    }

    /// The small muted text of section headings and the footer.
    pub fn caption_style(&self) -> TextStyle {
        TextStyle {
            px: self.caption_px,
            color: self.theme.text_muted,
            z: 0.2,
        }
    }

    /// A section heading at the cursor, with `meta` (a count or a page) at the right.
    pub fn heading(&mut self, label: &str, meta: &str) {
        let style = self.caption_style();
        let meta_w = self.theme.text_width(meta, style.px);
        let label_w = (self.w - meta_w - 6.0).max(0.0);
        self.text(label, [self.x, self.y], label_w, style);
        if self.w > meta_w + 8.0 {
            let meta_x = (self.x + self.w - meta_w).max(self.x);
            self.text(meta, [meta_x, self.y], meta_w + 2.0, style);
        }
    }

    /// A whisper-quiet hairline across the column at the cursor.
    pub fn divider(&mut self) {
        let fill = self.theme.border_subtle.with_alpha(0.32);
        self.boxed(
            [self.x, self.y, self.w, 1.0],
            BoxStyle::flat(fill, 0.0, 0.08),
        );
    }

    /// One line of text in a box across the column.
    pub fn bar(&mut self, y: f32, style: BoxStyle, text: impl Into<String>, text_style: TextStyle) {
        let Some(r) = self.boxed([self.x, y, self.w, BAR_H], style) else {
            return;
        };
        if r[2] > 10.0 {
            let max_width = (r[2] - 12.0).max(0.0);
            self.text_in(text, r[0] + 6.0, r, max_width, text_style);
        }
    }

    /// A slim vertical accent bar down the left of `rect`: active, focused, urgent or armed.
    pub fn side_bar(&mut self, rect: [f32; 4], inset: (f32, f32), fill: Color) {
        let h = rect[3] - inset.1 * 2.0;
        if rect[3] > 8.0 {
            self.boxed(
                [rect[0] + inset.0, rect[1] + inset.1, 2.0, h.max(2.0)],
                BoxStyle::flat(fill, 1.0, 0.15),
            );
        }
    }

    /// A clickable box with its label centered between `pad` (left and right).
    pub fn pill(
        &mut self,
        rect: [f32; 4],
        id: impl Into<String>,
        label: (&str, f32),
        pad: (f32, f32),
        look: (Ink, f32),
    ) -> Option<[f32; 4]> {
        let (ink, border_width) = look;
        let r = self.boxed(
            rect,
            BoxStyle {
                fill: ink.fill,
                border: ink.border,
                border_width,
                radius: self.theme.radius_sm,
                z: 0.1,
            },
        )?;
        let (label, px) = label;
        if r[2] > 6.0 && !label.is_empty() {
            let inner_w = (r[2] - pad.0 - pad.1).max(0.0);
            let spare = (inner_w - self.theme.text_width(label, px)).max(0.0);
            let style = TextStyle {
                px,
                color: ink.text,
                z: 0.2,
            };
            self.text_in(label, r[0] + pad.0 + spare * 0.5, r, inner_w, style);
        }
        self.hit(id, r);
        Some(r)
    }

    /// A borderless tonal button with a slim accent bar while `active`.
    pub fn button(&mut self, rect: [f32; 4], id: &str, label: &str, active: bool, px: f32) {
        let pad = (if active { 8.0 } else { 5.0 }, 5.0);
        let look = self.selectable(active);
        let Some(r) = self.pill(rect, id, (label, px), pad, look) else {
            return;
        };
        if active && r[2] > 10.0 {
            self.side_bar(r, (3.0, 5.0), self.theme.accent);
        }
    }

    /// Borderless tonal colours of something that is selected or not.
    pub fn selectable(&self, selected: bool) -> (Ink, f32) {
        let t = self.theme;
        if selected {
            let ink = Ink {
                fill: t.bg_selected,
                border: Color([0.0; 4]),
                text: t.text_primary,
            };
            (ink, 0.0)
        } else {
            let ink = Ink {
                fill: t.bg_raised.with_alpha(0.50),
                border: Color([0.0; 4]),
                text: t.text_muted,
            };
            (ink, 0.0)
        }
    }
}
