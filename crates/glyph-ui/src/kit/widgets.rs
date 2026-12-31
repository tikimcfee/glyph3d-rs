//! Core immediate-mode widgets for `glyph_ui::kit` (zero internal clips, hover-automatic,
//! WCAG-AA calibrated).

use crate::display_width::{display_width, truncate_with_ellipsis};
use crate::draw::text_y_centered;
use crate::kit::canvas::Canvas;
use crate::kit::layout_helpers::{RowCursor, WrapRow};
use crate::kit::style::{
    badge_style, button_style, calibrate_over_fill, chip_style, chip_style_tinted, ensure_contrast,
    ink_on, pill_width, solid_btn_style, subtle_btn_style, ButtonTone, SemanticColors,
    WCAG_AA_TEXT_RATIO,
};
use crate::kit::z;
use crate::text_input::TextInputState;
use crate::theme::Color;

/// Outcome returned by [`ConfirmState::handle_hit`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmOutcome<K> {
    None,
    Armed,
    Cancelled,
    Confirmed(K),
}

/// Two-step destructive action confirmation state machine paired with [`Canvas::confirm_button`].
///
/// Tracks one armed key `K` at a time and handles hit IDs `<prefix>:req`, `<prefix>:cancel`, and
/// `<prefix>:ok`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmState<K> {
    pending: Option<K>,
}

impl<K> Default for ConfirmState<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K> ConfirmState<K> {
    /// Construct an idle (unarmed) [`ConfirmState`].
    #[must_use]
    pub const fn new() -> Self {
        Self { pending: None }
    }

    /// Currently armed key, if any.
    #[inline]
    #[must_use]
    pub const fn pending(&self) -> Option<&K> {
        self.pending.as_ref()
    }

    /// Arm confirmation for `key`.
    pub fn arm(&mut self, key: K) {
        self.pending = Some(key);
    }

    /// Cancel any pending confirmation, returning `true` if one was armed.
    pub fn clear(&mut self) -> bool {
        self.pending.take().is_some()
    }
}

impl<K: Eq> ConfirmState<K> {
    /// Whether `key` is currently armed awaiting final confirmation.
    #[inline]
    #[must_use]
    pub fn is_pending(&self, key: &K) -> bool {
        self.pending.as_ref() == Some(key)
    }

    /// Process a hit ID against `<prefix>:req`, `<prefix>:cancel`, and `<prefix>:ok` for `key`.
    pub fn handle_hit(&mut self, hit_id: &str, prefix: &str, key: K) -> ConfirmOutcome<K> {
        let Some(rest) = hit_id.strip_prefix(prefix) else {
            return ConfirmOutcome::None;
        };
        match rest {
            ":req" => {
                self.pending = Some(key);
                ConfirmOutcome::Armed
            }
            ":cancel" => {
                self.pending = None;
                ConfirmOutcome::Cancelled
            }
            ":ok" => {
                if self.pending.as_ref() == Some(&key) {
                    self.pending = None;
                    ConfirmOutcome::Confirmed(key)
                } else {
                    self.pending = None;
                    ConfirmOutcome::None
                }
            }
            _ => ConfirmOutcome::None,
        }
    }
}

/// Visual presentation mode for [`Canvas::choice_strip`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChoiceStyle {
    /// Tab strip with active accent underline indicator.
    #[default]
    Tabs,
    /// Segmented choice pills inside a shared subtle tray when non-wrapping.
    Segmented,
}

/// One selectable option inside [`Canvas::choice_strip`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChoiceItem<'a> {
    pub label: &'a str,
    pub hit_id: &'a str,
    pub active: bool,
    pub tone: Option<Color>,
}

/// Semantic severity tone for [`Canvas::banner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerTone {
    Info,
    Success,
    Warning,
    Danger,
}

/// One proportional slice inside [`Canvas::segmented_bar`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarSegment<'a> {
    /// Fraction of the bar width (`0.0..=1.0`).
    pub frac: f32,
    pub color: Color,
    /// Preferred inline label shown when space permits.
    pub full_label: &'a str,
    /// Compact fallback label shown when `full_label` does not fit.
    pub short_label: &'a str,
}

/// Optional right-anchored reserve/threshold overlay for [`Canvas::segmented_bar`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReserveMarker {
    /// Fraction of total bar width reserved from the right edge (`0.0..=1.0`).
    pub frac_from_right: f32,
    pub color: Color,
}

impl Canvas<'_> {
    /// Widget #1 — `Button`: emphasis-toned button with automatic hover detection and WCAG-AA
    /// contrast calibration.
    pub fn button(
        &mut self,
        rect: [f32; 4],
        hit_id: Option<&str>,
        label: &str,
        tone: ButtonTone,
        disabled: bool,
    ) -> Option<[f32; 4]> {
        let hovered = !disabled && hit_id.is_some_and(|id| self.is_hovered(id));
        let style = button_style(tone, hovered, disabled, self.theme);
        let active_hit = if disabled { None } else { hit_id };
        self.pill(rect, active_hit, label, self.small_px, style, z::CONTROL)
    }

    /// Widget #2 — `ConfirmButton`: two-step destructive confirmation allocated right-to-left
    /// inside `row`.
    ///
    /// Emits `<prefix>:req` (idle, tinted danger) or `<prefix>:cancel` ("Keep") + `<prefix>:ok`
    /// (solid danger) when `armed`. Returns `true` if at least one control fit inside `row`.
    pub fn confirm_button(
        &mut self,
        row: &mut RowCursor,
        prefix: &str,
        idle_label: &str,
        confirm_label: &str,
        armed: bool,
        gap: f32,
    ) -> bool {
        let sem = SemanticColors::from_theme(self.theme);
        let btn_h = (row.height() - 4.0).clamp(20.0, 28.0);
        if armed {
            let ok_id = format!("{prefix}:ok");
            let cancel_id = format!("{prefix}:cancel");
            let ok_w = pill_width(self.theme, confirm_label, self.small_px, 18.0, 56.0, 180.0);
            let cancel_w = pill_width(self.theme, "Keep", self.small_px, 18.0, 48.0, 84.0);
            let mut placed = false;
            if let Some(ok_rect) = row.take_right(ok_w, btn_h, gap) {
                let _ = self.button(
                    ok_rect,
                    Some(&ok_id),
                    confirm_label,
                    ButtonTone::Solid(sem.danger),
                    false,
                );
                placed = true;
            }
            if let Some(cancel_rect) = row.take_right(cancel_w, btn_h, gap) {
                let _ = self.button(
                    cancel_rect,
                    Some(&cancel_id),
                    "Keep",
                    ButtonTone::Subtle,
                    false,
                );
                placed = true;
            }
            placed
        } else {
            let req_id = format!("{prefix}:req");
            let req_w = pill_width(self.theme, idle_label, self.small_px, 18.0, 52.0, 160.0);
            if let Some(req_rect) = row.take_right(req_w, btn_h, gap) {
                let _ = self.button(
                    req_rect,
                    Some(&req_id),
                    idle_label,
                    ButtonTone::Tinted(sem.danger),
                    false,
                );
                true
            } else {
                false
            }
        }
    }

    /// Widget #3 — `TogglePill`: full-capsule switch or labeled toggle chip (`ON`/`OFF`,
    /// `Dry-Run`, `Hidden`, etc.).
    pub fn toggle_pill(
        &mut self,
        rect: [f32; 4],
        hit_id: &str,
        label: &str,
        active: bool,
        tone: Option<Color>,
    ) -> Option<[f32; 4]> {
        let hovered = self.is_hovered(hit_id);
        let style = if active {
            solid_btn_style(
                tone.unwrap_or(self.theme.accent),
                hovered,
                false,
                self.theme,
            )
        } else {
            subtle_btn_style(self.theme, hovered, false)
        };
        let radius = (rect[3] * 0.5).max(self.theme.radius_sm);
        self.pill_radius(
            rect,
            Some(hit_id),
            label,
            self.tiny_px,
            style,
            radius,
            z::CONTROL,
        )
    }

    /// Widget #4 — `ChoiceStrip`: unified tab bar and segmented choice selector with optional
    /// multi-row [`WrapRow`] wrapping. Returns the vertical height consumed.
    pub fn choice_strip(
        &mut self,
        rect: [f32; 4],
        items: &[ChoiceItem<'_>],
        style: ChoiceStyle,
        wrap: bool,
    ) -> f32 {
        if items.is_empty() || rect[2] <= 1.0 || rect[3] <= 1.0 {
            return 0.0;
        }
        let gap_x = match style {
            ChoiceStyle::Tabs => 6.0,
            ChoiceStyle::Segmented => 4.0,
        };
        let gap_y = 6.0;
        let pad_in = if style == ChoiceStyle::Segmented && !wrap {
            3.0
        } else {
            0.0
        };

        if style == ChoiceStyle::Segmented && !wrap {
            let _ = self.boxed(
                rect,
                self.theme.bg_bar.with_alpha(0.75),
                self.theme.border_subtle.with_alpha(0.55),
                1.0,
                self.theme.radius_sm,
                z::CONTROL - 0.01,
            );
        }

        let inner = [
            rect[0] + pad_in,
            rect[1] + pad_in,
            (rect[2] - pad_in * 2.0).max(0.0),
            (rect[3] - pad_in * 2.0).max(0.0),
        ];
        if inner[2] <= 1.0 || inner[3] <= 1.0 {
            return 0.0;
        }

        if wrap {
            let row_h = inner[3].clamp(22.0, 28.0);
            let mut flow = WrapRow::new(inner, row_h, gap_x, gap_y);
            for item in items {
                let item_w =
                    pill_width(self.theme, item.label, self.small_px, 18.0, 44.0, inner[2]);
                let Some(slot) = flow.next(item_w) else {
                    break;
                };
                self.paint_choice_item(slot, item, style);
            }
            flow.used_height() + pad_in * 2.0
        } else {
            let mut row = RowCursor::new(inner, 0.0);
            let pill_h = inner[3].clamp(20.0, 32.0);
            let mut placed_any = false;
            for item in items {
                let item_w =
                    pill_width(self.theme, item.label, self.small_px, 18.0, 40.0, inner[2]);
                let Some(slot) = row.take_left(item_w, pill_h, gap_x) else {
                    break;
                };
                self.paint_choice_item(slot, item, style);
                placed_any = true;
            }
            if placed_any {
                rect[3]
            } else {
                0.0
            }
        }
    }

    fn paint_choice_item(&mut self, slot: [f32; 4], item: &ChoiceItem<'_>, style: ChoiceStyle) {
        let hovered = self.is_hovered(item.hit_id);
        let pill_style = match item.tone {
            Some(tone) => chip_style_tinted(self.theme, tone, item.active, hovered),
            None => chip_style(self.theme, item.active, hovered),
        };
        if let Some(r) = self.pill(
            slot,
            Some(item.hit_id),
            item.label,
            self.small_px,
            pill_style,
            z::CONTROL,
        ) {
            if style == ChoiceStyle::Tabs && item.active && r[2] > 12.0 && r[3] > 6.0 {
                let bar_col = item.tone.unwrap_or(self.theme.accent);
                let _ = self.flat(
                    [r[0] + 6.0, r[1] + r[3] - 2.5, r[2] - 12.0, 2.0],
                    bar_col,
                    1.0,
                    z::CONTROL + 0.05,
                );
            }
        }
    }

    /// Widget #5 — `TextInput`: single-line input box with grapheme/column caret windowing,
    /// dimmed placeholder, focus ring, and accent caret bar.
    pub fn text_input(
        &mut self,
        rect: [f32; 4],
        hit_id: &str,
        state: &TextInputState,
        placeholder: &str,
        focused: bool,
    ) -> Option<[f32; 4]> {
        let t = self.theme;
        let hovered = self.is_hovered(hit_id);
        let (fill, border, bw) = if focused {
            (t.bg_bar.with_alpha(1.0), t.border_focused, 1.5)
        } else if hovered {
            (
                t.bg_bar.with_alpha(0.95),
                t.border_focused.with_alpha(0.60),
                1.0,
            )
        } else {
            (
                t.bg_bar.with_alpha(0.92),
                t.border_subtle.with_alpha(0.70),
                1.0,
            )
        };
        let r = self.boxed(rect, fill, border, bw, t.radius_sm, z::CONTROL)?;
        self.hit(hit_id, r);

        let pad_x = 9.0;
        let inner_w = (r[2] - pad_x * 2.0).max(0.0);
        if inner_w <= 4.0 {
            return Some(r);
        }
        let tx = r[0] + pad_x;
        let ty = text_y_centered(r, self.small_px);
        let value = state.as_str();

        if value.is_empty() {
            // Intentionally dimmed placeholder (`alpha = 0.50 < AuditConfig::min_contrast_alpha`).
            self.text(
                [tx, ty],
                placeholder,
                t.text_muted.with_alpha(0.50),
                self.small_px,
                inner_w,
                z::CONTROL + 0.04,
            );
            if focused {
                let caret_h = (r[3] - 10.0).max(10.0).min(r[3] - 2.0);
                let caret_y = r[1] + (r[3] - caret_h) * 0.5;
                let _ = self.flat(
                    [tx, caret_y, 1.5, caret_h],
                    t.accent,
                    0.75,
                    z::CONTROL + 0.08,
                );
            }
            return Some(r);
        }

        let max_cols = t.cols_in(inner_w, self.small_px).max(1);
        let target_caret_chars = state.cursor_chars();
        let mut caret_byte = value.len();
        let mut prefix_cols = 0usize;
        for (seen_chars, (byte_idx, ch)) in value.char_indices().enumerate() {
            if seen_chars == target_caret_chars {
                caret_byte = byte_idx;
                break;
            }
            let mut buf = [0u8; 4];
            prefix_cols += display_width(ch.encode_utf8(&mut buf));
        }

        let mut start_byte = 0usize;
        if prefix_cols >= max_cols {
            for (byte_idx, ch) in value[..caret_byte].char_indices() {
                start_byte = byte_idx;
                if prefix_cols < max_cols {
                    break;
                }
                let mut buf = [0u8; 4];
                prefix_cols = prefix_cols.saturating_sub(display_width(ch.encode_utf8(&mut buf)));
                start_byte = byte_idx + ch.len_utf8();
            }
        }

        let visible_slice = &value[start_byte..];
        let clipped = truncate_with_ellipsis(visible_slice, max_cols);

        self.text(
            [tx, ty],
            clipped.as_ref(),
            t.text_primary,
            self.small_px,
            inner_w,
            z::CONTROL + 0.04,
        );

        if focused {
            let before_caret = &value[start_byte..caret_byte];
            let caret_offset = t.text_width(before_caret, self.small_px);
            let caret_x = (tx + caret_offset).min(r[0] + r[2] - pad_x - 1.5);
            let caret_h = (r[3] - 10.0).max(10.0).min(r[3] - 2.0);
            let caret_y = r[1] + (r[3] - caret_h) * 0.5;
            let _ = self.flat(
                [caret_x, caret_y, 1.5, caret_h],
                t.accent,
                0.75,
                z::CONTROL + 0.08,
            );
        }

        Some(r)
    }

    /// Widget #6 — `Card`: opaque panel with subtle border, optional left accent stripe, and
    /// optional header strip. Returns the usable inner content rectangle.
    pub fn card(
        &mut self,
        rect: [f32; 4],
        title: Option<&str>,
        accent_stripe: Option<Color>,
    ) -> [f32; 4] {
        let Some(r) = self.boxed(
            rect,
            self.theme.bg_panel.with_alpha(1.0),
            self.theme.border_subtle.with_alpha(0.72),
            1.0,
            self.theme.radius_md,
            z::CARD,
        ) else {
            return [0.0; 4];
        };

        let stripe_inset = if let Some(col) = accent_stripe {
            let _ = self.outlined_corners(
                [r[0] + 1.0, r[1] + 1.0, 3.0, (r[3] - 2.0).max(0.0)],
                col,
                Color([0.0; 4]),
                0.0,
                (self.theme.radius_md - 1.0).max(1.0),
                1 | 8,
                z::CARD_HEADER + 0.01,
            );
            4.0
        } else {
            0.0
        };

        let mut inner_y = r[1] + 1.0;
        let mut inner_h = (r[3] - 2.0).max(0.0);

        if let Some(lbl) = title {
            let hdr_h = (self.small_px + 14.0).clamp(24.0, 32.0).min(inner_h);
            if hdr_h >= 12.0 {
                let hdr_rect = [
                    r[0] + 1.0 + stripe_inset,
                    r[1] + 1.0,
                    (r[2] - 2.0 - stripe_inset).max(0.0),
                    hdr_h,
                ];
                let _ = self.outlined_corners(
                    hdr_rect,
                    self.theme.bg_raised.with_alpha(1.0),
                    Color([0.0; 4]),
                    0.0,
                    (self.theme.radius_md - 1.0).max(1.0),
                    if stripe_inset > 0.0 { 4 } else { 4 | 8 },
                    z::CARD_HEADER,
                );
                let _ = self.flat(
                    [hdr_rect[0], hdr_rect[1] + hdr_h - 1.0, hdr_rect[2], 1.0],
                    self.theme.border_subtle.with_alpha(0.55),
                    0.0,
                    z::CARD_HEADER + 0.01,
                );
                self.text(
                    [hdr_rect[0] + 10.0, text_y_centered(hdr_rect, self.tiny_px)],
                    lbl,
                    self.theme.text_muted,
                    self.tiny_px,
                    (hdr_rect[2] - 20.0).max(0.0),
                    z::CARD_HEADER + 0.02,
                );
                inner_y = r[1] + 1.0 + hdr_h;
                inner_h = (r[1] + r[3] - 1.0 - inner_y).max(0.0);
            }
        }

        let inner_x = r[0] + 1.0 + stripe_inset;
        let inner_w = (r[2] - 2.0 - stripe_inset).max(0.0);
        [inner_x, inner_y, inner_w, inner_h]
    }

    /// Widget #7 — `StatusBadge`: non-interactive rounded semantic pill with WCAG-AA calibrated
    /// text and optional leading 7px status dot.
    pub fn status_badge(
        &mut self,
        rect: [f32; 4],
        label: &str,
        tone: Color,
        dot: bool,
    ) -> Option<[f32; 4]> {
        let style = badge_style(tone, self.theme);
        let radius = (rect[3] * 0.5).max(self.theme.radius_sm);
        let r = self.boxed(
            rect,
            style.fill,
            style.border,
            style.border_width,
            radius,
            z::CONTROL,
        )?;
        if dot && r[2] >= 22.0 {
            let dot_d = 7.0_f32.min((r[3] - 4.0).max(2.0));
            let dot_y = r[1] + (r[3] - dot_d) * 0.5;
            let _ = self.flat(
                [r[0] + 8.0, dot_y, dot_d, dot_d],
                style.text,
                dot_d * 0.5,
                z::CONTROL + 0.03,
            );
            let text_x = r[0] + 8.0 + dot_d + 5.0;
            let text_w = (r[0] + r[2] - text_x - 7.0).max(0.0);
            self.text(
                [text_x, text_y_centered(r, self.tiny_px)],
                label,
                style.text,
                self.tiny_px,
                text_w,
                z::CONTROL + 0.04,
            );
        } else {
            self.text_centered(r, label, style.text, self.tiny_px, 6.0, z::CONTROL + 0.04);
        }
        Some(r)
    }

    /// Widget #8 — `Banner`: full-width semantic notification strip using [`RowCursor`] for
    /// right-aligned action and dismiss controls.
    pub fn banner(
        &mut self,
        rect: [f32; 4],
        tone: BannerTone,
        msg: &str,
        action: Option<(&str, &str)>,
        dismiss_hit: Option<&str>,
    ) -> Option<[f32; 4]> {
        let sem = SemanticColors::from_theme(self.theme);
        let tone_col = match tone {
            BannerTone::Info => sem.info,
            BannerTone::Success => sem.success,
            BannerTone::Warning => sem.warning,
            BannerTone::Danger => sem.danger,
        };
        let fill = tone_col.with_alpha(0.16);
        let r = self.boxed(
            rect,
            fill,
            tone_col.with_alpha(0.62),
            1.0,
            self.theme.radius_sm,
            z::CARD,
        )?;
        let _ = self.outlined_corners(
            [r[0] + 1.0, r[1] + 1.0, 3.0, (r[3] - 2.0).max(0.0)],
            tone_col,
            Color([0.0; 4]),
            0.0,
            (self.theme.radius_sm - 1.0).max(1.0),
            1 | 8,
            z::CARD + 0.02,
        );

        let content_rect = [r[0] + 4.0, r[1], (r[2] - 4.0).max(0.0), r[3]];
        let mut row = RowCursor::new(content_rect, 8.0);
        let btn_h = (r[3] - 8.0).clamp(20.0, 26.0);

        if let Some(d_hit) = dismiss_hit {
            let dw = pill_width(self.theme, "Dismiss", self.small_px, 18.0, 62.0, 96.0);
            if let Some(dr) = row.take_right(dw, btn_h, 6.0) {
                let _ = self.button(dr, Some(d_hit), "Dismiss", ButtonTone::Subtle, false);
            }
        }
        if let Some((act_label, act_hit)) = action {
            let aw = pill_width(self.theme, act_label, self.small_px, 18.0, 56.0, 140.0);
            if let Some(ar) = row.take_right(aw, btn_h, 6.0) {
                let _ = self.button(
                    ar,
                    Some(act_hit),
                    act_label,
                    ButtonTone::Solid(tone_col),
                    false,
                );
            }
        }
        if let Some(msg_slot) = row.take_remaining(r[3]) {
            let ink = calibrate_over_fill(
                self.theme.text_primary,
                fill,
                self.theme,
                WCAG_AA_TEXT_RATIO,
            );
            self.text(
                [msg_slot[0], text_y_centered(msg_slot, self.small_px)],
                msg,
                ink,
                self.small_px,
                msg_slot[2],
                z::CONTENT,
            );
        }
        Some(r)
    }

    /// Widget #10 — `SegmentedBar`: multi-segment proportional bar with auto-fitting
    /// `full -> short -> hidden` inline labels and optional right-anchored reserve threshold.
    pub fn segmented_bar(
        &mut self,
        rect: [f32; 4],
        segments: &[BarSegment<'_>],
        reserve_marker: Option<ReserveMarker>,
    ) -> Option<[f32; 4]> {
        let r = self.boxed(
            rect,
            self.theme.bg_bar.with_alpha(1.0),
            self.theme.border_subtle.with_alpha(0.65),
            1.0,
            self.theme.radius_sm,
            z::CONTROL,
        )?;
        let ix = r[0] + 1.0;
        let iy = r[1] + 1.0;
        let iw = (r[2] - 2.0).max(0.0);
        let ih = (r[3] - 2.0).max(0.0);
        if iw <= 1.0 || ih <= 1.0 {
            return Some(r);
        }

        let inner_rad = (self.theme.radius_sm - 1.0).max(1.0);
        let mut used_frac = 0.0_f32;
        for seg in segments {
            if !seg.frac.is_finite() || seg.frac <= 0.0 {
                continue;
            }
            let remaining = (1.0 - used_frac).max(0.0);
            if remaining <= 1e-4 {
                break;
            }
            let f = seg.frac.min(remaining);
            let sx = ix + iw * used_frac;
            let sw = iw * f;
            used_frac += f;
            if sw < 1.5 {
                continue;
            }
            let seg_fill = seg.color.with_alpha(1.0);
            let seg_rect = [sx, iy, sw, ih];
            let _ = self.flat(
                seg_rect,
                seg_fill,
                inner_rad.min(sw * 0.5),
                z::CONTROL + 0.02,
            );

            if ih >= self.tiny_px + 2.0 && sw >= 14.0 {
                let avail_w = sw - 8.0;
                let chosen = if !seg.full_label.is_empty()
                    && self.theme.text_width(seg.full_label, self.tiny_px) <= avail_w
                {
                    Some(seg.full_label)
                } else if !seg.short_label.is_empty()
                    && self.theme.text_width(seg.short_label, self.tiny_px) <= avail_w
                {
                    Some(seg.short_label)
                } else {
                    None
                };
                if let Some(lbl) = chosen {
                    let ink = ensure_contrast(ink_on(seg_fill), seg_fill, WCAG_AA_TEXT_RATIO);
                    self.text_centered(seg_rect, lbl, ink, self.tiny_px, 4.0, z::CONTROL + 0.05);
                }
            }
        }

        if let Some(marker) = reserve_marker {
            if marker.frac_from_right.is_finite()
                && marker.frac_from_right > 0.0
                && marker.frac_from_right < 1.0
            {
                let rw = iw * marker.frac_from_right;
                let rx = ix + iw - rw;
                let _ = self.flat(
                    [rx, iy, rw, ih],
                    marker.color.with_alpha(0.16),
                    0.0,
                    z::CONTROL + 0.03,
                );
                let _ = self.flat(
                    [(rx - 1.0).max(ix), iy, 2.0, ih],
                    marker.color.with_alpha(0.90),
                    0.0,
                    z::CONTROL + 0.06,
                );
            }
        }

        Some(r)
    }

    /// Convenience 1-segment meter bar with a top readout row (`label`, `primary`, `right_note`).
    pub fn meter_bar(
        &mut self,
        rect: [f32; 4],
        label: &str,
        primary: &str,
        right_note: &str,
        frac: f32,
        fill_col: Color,
    ) -> Option<[f32; 4]> {
        if rect.iter().any(|v| !v.is_finite()) || rect[2] <= 4.0 || rect[3] <= 4.0 {
            return None;
        }
        let header_h = (self.small_px + 4.0).min((rect[3] - 8.0).max(0.0));
        if header_h >= self.tiny_px {
            let hdr_rect = [rect[0], rect[1], rect[2], header_h];
            let mut row = RowCursor::new(hdr_rect, 0.0);
            if !right_note.is_empty() {
                let rw = self
                    .theme
                    .text_width(right_note, self.tiny_px)
                    .ceil()
                    .min(rect[2] * 0.45);
                if let Some(rr) = row.take_right(rw, header_h, 8.0) {
                    self.text_right(
                        [rr[0], text_y_centered(rr, self.tiny_px)],
                        rr[2],
                        right_note,
                        self.theme.text_muted,
                        self.tiny_px,
                        z::CONTENT,
                    );
                }
            }
            if !label.is_empty() {
                let lw = self
                    .theme
                    .text_width(label, self.tiny_px)
                    .ceil()
                    .min(row.remaining_width());
                if let Some(lr) = row.take_left(lw, header_h, 8.0) {
                    self.text(
                        [lr[0], text_y_centered(lr, self.tiny_px)],
                        label,
                        self.theme.text_muted,
                        self.tiny_px,
                        lr[2],
                        z::CONTENT,
                    );
                }
            }
            if !primary.is_empty() {
                if let Some(pr) = row.take_remaining(header_h) {
                    self.text(
                        [pr[0], text_y_centered(pr, self.small_px)],
                        primary,
                        self.theme.text_primary,
                        self.small_px,
                        pr[2],
                        z::CONTENT,
                    );
                }
            }
        }

        let bar_y = rect[1] + header_h + 3.0;
        let bar_h = (rect[1] + rect[3] - bar_y).max(6.0).min(rect[3]);
        let clamped = if frac.is_finite() {
            frac.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let seg = [BarSegment {
            frac: clamped,
            color: fill_col,
            full_label: "",
            short_label: "",
        }];
        let _ = self.segmented_bar([rect[0], bar_y, rect[2], bar_h], &seg, None);
        Some(rect)
    }
}
