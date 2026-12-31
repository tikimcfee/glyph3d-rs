//! Reusable floating modal chrome (`ModalShell` + [`ModalGeom`]).

use crate::draw::text_y_centered;
use crate::kit::canvas::Canvas;
use crate::kit::layout_helpers::RowCursor;
use crate::kit::style::{pill_width, ButtonTone};
use crate::kit::z;
use crate::theme::Color;

/// Computed layout regions emitted by [`Canvas::modal_shell`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModalGeom {
    /// Outer centered modal card rectangle.
    pub card: [f32; 4],
    /// Scrollable/main body region below the header strip and above [`Self::footer`].
    pub body: [f32; 4],
    /// Optional footer strip at the bottom of the card (`height == 0` when no footer requested).
    pub footer: [f32; 4],
}

impl Canvas<'_> {
    /// Widget #11 — `ModalShell`: renders backdrop scrim (`<prefix>:scrim`), soft drop shadow,
    /// centered opaque card (`<prefix>:card`), header strip with title + Close button
    /// (`<prefix>:close`), and a 44px footer slot.
    pub fn modal_shell(
        &mut self,
        prefix: &str,
        title: &str,
        size: (f32, f32),
        border: Color,
    ) -> ModalGeom {
        self.modal_shell_with_footer(prefix, title, size, border, 44.0)
    }

    /// Variant of [`Self::modal_shell`] with an explicit footer strip height (`0.0` omits the
    /// footer reservation and gives full height to [`ModalGeom::body`]).
    pub fn modal_shell_with_footer(
        &mut self,
        prefix: &str,
        title: &str,
        size: (f32, f32),
        border: Color,
        footer_h: f32,
    ) -> ModalGeom {
        let (w, h) = self.bounds();
        if w <= 1.0 || h <= 1.0 {
            return ModalGeom::default();
        }

        // 1. Backdrop scrim.
        let scrim_id = format!("{prefix}:scrim");
        let _ = self.flat([0.0, 0.0, w, h], self.theme.bg_scrim, 0.0, z::MODAL_SCRIM);
        self.hit(&scrim_id, [0.0, 0.0, w, h]);

        // 2. Centered clamped card geometry.
        let max_w = (w - 24.0).max(w.min(260.0));
        let max_h = (h - 24.0).max(h.min(180.0));
        let cw = if size.0.is_finite() {
            size.0.clamp(220.0_f32.min(max_w), max_w)
        } else {
            max_w
        };
        let ch = if size.1.is_finite() {
            size.1.clamp(160.0_f32.min(max_h), max_h)
        } else {
            max_h
        };
        let cx = ((w - cw) * 0.5).floor();
        let cy = ((h - ch) * 0.5).floor();
        let card = [cx, cy, cw, ch];

        // 3. Soft drop shadow + opaque card.
        self.shadow(
            [cx, cy + 8.0, cw, ch],
            Color::rgba(0.0, 0.0, 0.0, 0.48),
            self.theme.radius_md,
            24.0,
            z::MODAL_SHADOW,
        );
        let _ = self.boxed(
            card,
            self.theme.bg_panel.with_alpha(1.0),
            border,
            1.5,
            self.theme.radius_md,
            z::MODAL_CARD,
        );
        let card_id = format!("{prefix}:card");
        self.hit(&card_id, card);

        // 4. Header strip with title and hover-aware Close button.
        let hdr_h = 40.0_f32.min((ch - 8.0).max(24.0));
        let hdr_rect = [cx + 1.5, cy + 1.5, (cw - 3.0).max(0.0), hdr_h];
        let _ = self.outlined_corners(
            hdr_rect,
            self.theme.bg_raised.with_alpha(1.0),
            Color([0.0; 4]),
            0.0,
            (self.theme.radius_md - 1.5).max(2.0),
            4 | 8,
            z::MODAL_HEADER,
        );
        let _ = self.flat(
            [hdr_rect[0], hdr_rect[1] + hdr_h, hdr_rect[2], 1.0],
            self.theme.border_subtle.with_alpha(0.65),
            0.0,
            z::MODAL_HEADER + 0.01,
        );

        let mut hdr_row = RowCursor::new(hdr_rect, 14.0);
        let close_id = format!("{prefix}:close");
        let close_w = pill_width(self.theme, "Close", self.small_px, 20.0, 58.0, 84.0);
        if let Some(close_rect) = hdr_row.take_right(close_w, 26.0, 10.0) {
            let hovered = self.is_hovered(&close_id);
            let close_style =
                crate::kit::style::button_style(ButtonTone::Subtle, hovered, false, self.theme);
            let _ = self.pill(
                close_rect,
                Some(&close_id),
                "Close",
                self.small_px,
                close_style,
                z::MODAL_CONTENT,
            );
        }
        if let Some(title_rect) = hdr_row.take_remaining(hdr_h) {
            self.text(
                [title_rect[0], text_y_centered(title_rect, self.font_px)],
                title,
                self.theme.text_primary,
                self.font_px,
                title_rect[2],
                z::MODAL_CONTENT,
            );
        }

        let pad_x = 16.0;
        let inner_x = cx + pad_x;
        let inner_w = (cw - pad_x * 2.0).max(0.0);
        let body_top = cy + 1.5 + hdr_h + 12.0;
        let clamped_footer = if footer_h.is_finite() && footer_h > 0.0 {
            footer_h.min((cy + ch - body_top - 12.0).max(0.0))
        } else {
            0.0
        };
        let footer = if clamped_footer > 0.0 {
            [
                inner_x,
                cy + ch - clamped_footer - 8.0,
                inner_w,
                clamped_footer,
            ]
        } else {
            [inner_x, cy + ch - 12.0, inner_w, 0.0]
        };
        let body_bottom = if clamped_footer > 0.0 {
            footer[1] - 8.0
        } else {
            cy + ch - 14.0
        };
        let body = [
            inner_x,
            body_top,
            inner_w,
            (body_bottom - body_top).max(0.0),
        ];

        ModalGeom { card, body, footer }
    }
}
