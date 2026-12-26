//! Layout rhythm constants, low-level modal painting primitives, vertical section cursor, and
//! pill/chip measurement helpers for the Fleet Spawn modal.

use super::model::{
    default_pick_kinds, SpawnHostChoice, SpawnModalModel, SpawnMode, DEFAULT_EFFORT_LEVELS,
    DEFAULT_PICK_KINDS,
};
use crate::draw::{join_prefix_str, text_y_centered, UiCanvas, UiDrawList};
use crate::layout::clean_non_neg;
use crate::theme::{Color, ThemeTokens};

// Layout rhythm constants (logical pixels).
pub(super) const CARD_MAX_W: f32 = 660.0;
pub(super) const CARD_MIN_W: f32 = 240.0;
pub(super) const HEADER_H: f32 = 30.0;
pub(super) const FOOTER_H: f32 = 30.0;
pub(super) const CAPTION_H: f32 = 14.0;
pub(super) const PILL_H: f32 = 24.0;
pub(super) const CHIP_H: f32 = 22.0;
pub(super) const INPUT_H: f32 = 28.0;
pub(super) const OPTIONS_H: f32 = 26.0;
pub(super) const ERROR_H: f32 = 28.0;
pub(super) const ROW_GAP: f32 = 5.0;
pub(super) const CHIP_GAP: f32 = 6.0;
pub(super) const SECTION_GAP: f32 = 9.0;

pub(super) const REMOTE_OPTIONS_NOTICE: &str =
    "Remote spawns use the target host's trust & permission settings";
pub(super) const DEFAULT_MODEL_PLACEHOLDER: &str = "harness default — or type any model id";
pub(super) const DEFAULT_BACKEND_PLACEHOLDER: &str = "claude, agy, codex, kimi...";

#[derive(Clone, Copy)]
pub(super) struct PillStyle {
    pub(super) fill: Color,
    pub(super) border: Color,
    pub(super) border_width: f32,
    pub(super) text: Color,
}

#[derive(Clone, Copy)]
pub(super) struct ChipFlow {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) max_w: f32,
    pub(super) max_y: f32,
    pub(super) row_h: f32,
    pub(super) font_px: f32,
    pub(super) max_rows: usize,
}

/// Vertical layout cursor tracking available column bounds while emitting stacked modal sections.
#[derive(Clone, Copy)]
pub(super) struct SectionCursor {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) width: f32,
    pub(super) max_y: f32,
}

impl SectionCursor {
    pub(super) fn fits(self, height: f32) -> bool {
        self.y + height <= self.max_y + 0.5
    }

    pub(super) fn advance(&mut self, delta: f32) {
        self.y += delta;
    }

    pub(super) fn chip_flow(self, row_h: f32, font_px: f32, max_rows: usize) -> ChipFlow {
        self.chip_flow_bounded(self.max_y, row_h, font_px, max_rows)
    }

    pub(super) fn chip_flow_bounded(
        self,
        max_y: f32,
        row_h: f32,
        font_px: f32,
        max_rows: usize,
    ) -> ChipFlow {
        ChipFlow {
            x: self.x,
            y: self.y,
            max_w: self.width,
            max_y,
            row_h,
            font_px,
            max_rows,
        }
    }
}

pub(super) struct ModalPainter<'a> {
    canvas: UiCanvas,
    pub(super) theme: &'a ThemeTokens,
    bounds: (f32, f32),
    pub(super) font_px: f32,
    pub(super) small_px: f32,
    pub(super) tiny_px: f32,
}

impl<'a> ModalPainter<'a> {
    pub(super) fn new(bounds: (f32, f32), theme: &'a ThemeTokens, model: &SpawnModalModel) -> Self {
        let font_px = clean_non_neg(theme.font_px).clamp(10.0, 18.0);
        let item_est = 16
            + model.hosts.len()
            + match model.mode {
                SpawnMode::Agent => {
                    model.harnesses.len()
                        + 2
                        + if model.auto_pick_active {
                            model.pick_kinds.len().max(DEFAULT_PICK_KINDS.len())
                        } else {
                            model.models.len() + DEFAULT_EFFORT_LEVELS.len() + 2
                        }
                        + model.cwd_chips.len()
                        + 6
                }
                SpawnMode::Shell => model.namespace_chips.len() + model.cwd_chips.len() + 6,
            };
        Self {
            canvas: UiCanvas::with_capacity(
                bounds.0,
                bounds.1,
                item_est + 8,
                item_est + 12,
                item_est + 4,
            )
            .measuring(theme),
            theme,
            bounds,
            font_px,
            small_px: (font_px - 1.0).clamp(9.0, 16.0),
            tiny_px: (font_px - 2.5).clamp(8.5, 14.0),
        }
    }

    pub(super) fn boxed(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        border: Color,
        border_width: f32,
        radius: f32,
        z: f32,
    ) -> Option<[f32; 4]> {
        self.canvas
            .boxed(rect, fill, (border, border_width), radius, z)
    }

    pub(super) fn flat(
        &mut self,
        rect: [f32; 4],
        fill: Color,
        radius: f32,
        z: f32,
    ) -> Option<[f32; 4]> {
        self.boxed(rect, fill, Color([0.0; 4]), 0.0, radius, z)
    }

    pub(super) fn hit(&mut self, id: impl Into<String>, rect: [f32; 4]) {
        if let Some(r) = self.canvas.clip(rect) {
            self.canvas.hit(id, r);
        }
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
        let text = text.into();
        if text.is_empty() || max_width <= 0.0 {
            return;
        }
        let x = pos[0].clamp(0.0, self.bounds.0);
        let y = pos[1].clamp(0.0, self.bounds.1);
        self.canvas
            .text([x, y], text, color, font_px.clamp(8.0, 24.0), max_width, z);
    }

    pub(super) fn text_centered(
        &mut self,
        rect: [f32; 4],
        label: &str,
        color: Color,
        font_px: f32,
        pad_x: f32,
        z: f32,
    ) {
        let max_w = (rect[2] - pad_x * 2.0).max(0.0);
        if max_w <= 2.0 || label.is_empty() {
            return;
        }
        let tw = self.theme.text_width(label, font_px).min(max_w);
        let x = rect[0] + ((rect[2] - tw) * 0.5).max(pad_x);
        self.text(
            [x, text_y_centered(rect, font_px)],
            label,
            color,
            font_px,
            max_w,
            z,
        );
    }

    pub(super) fn divider(&mut self, x: f32, y: f32, w: f32) {
        self.flat(
            [x, y, w, 1.0],
            self.theme.border_subtle.with_alpha(0.32),
            0.0,
            0.14,
        );
    }

    pub(super) fn caption(&mut self, x: f32, y: f32, w: f32, label: &str) {
        self.text([x, y], label, self.theme.text_muted, self.tiny_px, w, 0.22);
    }

    pub(super) fn pill(
        &mut self,
        rect: [f32; 4],
        id: Option<String>,
        label: &str,
        font_px: f32,
        style: PillStyle,
        z: f32,
    ) -> Option<[f32; 4]> {
        let r = self.boxed(
            rect,
            style.fill,
            style.border,
            style.border_width,
            self.theme.radius_sm,
            z,
        )?;
        self.text_centered(r, label, style.text, font_px, 6.0, z + 0.05);
        if let Some(hit_id) = id {
            self.hit(hit_id, r);
        }
        Some(r)
    }

    pub(super) fn text_input(
        &mut self,
        rect: [f32; 4],
        id: &str,
        value: &str,
        cursor: Option<usize>,
        placeholder: &str,
        focused: bool,
    ) {
        let t = self.theme;
        let (fill, border, bw) = if focused {
            (t.bg_bar.with_alpha(0.96), t.border_focused, 1.5)
        } else {
            (
                t.bg_bar.with_alpha(0.72),
                t.border_subtle.with_alpha(0.55),
                1.0,
            )
        };
        let Some(r) = self.boxed(rect, fill, border, bw, t.radius_sm, 0.16) else {
            return;
        };
        self.hit(id, r);

        let pad_x = 10.0;
        let inner_w = (r[2] - pad_x * 2.0).max(0.0);
        let tx = r[0] + pad_x;
        let ty = text_y_centered(r, self.small_px);

        if !value.is_empty() {
            self.text(
                [tx, ty],
                value,
                t.text_primary,
                self.small_px,
                inner_w,
                0.24,
            );
        } else if !placeholder.is_empty() {
            self.text(
                [tx, ty],
                placeholder,
                t.text_muted.with_alpha(0.65),
                self.small_px,
                inner_w,
                0.24,
            );
        }

        if focused && inner_w > 4.0 {
            let prefix_w = match cursor {
                Some(0) => 0.0,
                Some(caret_chars) => {
                    let prefix = value
                        .char_indices()
                        .nth(caret_chars)
                        .map_or(value, |(byte_idx, _)| &value[..byte_idx]);
                    self.theme.text_width(prefix, self.small_px)
                }
                None => self.theme.text_width(value, self.small_px),
            };
            let caret_x = (tx + prefix_w).min(r[0] + r[2] - pad_x - 1.5);
            let caret_h = (r[3] - 10.0).max(10.0);
            let caret_y = r[1] + (r[3] - caret_h) * 0.5;
            self.flat([caret_x, caret_y, 1.5, caret_h], t.accent, 0.75, 0.30);
        }
    }

    /// Render a wrapped set of clickable chips, returning the vertical height consumed.
    pub(super) fn chip_rows(
        &mut self,
        flow: ChipFlow,
        items: &[(String, String, PillStyle)],
    ) -> f32 {
        if items.is_empty()
            || flow.max_rows == 0
            || flow.y + flow.row_h > flow.max_y + 0.5
            || flow.max_w <= 12.0
        {
            return 0.0;
        }
        let mut cx = flow.x;
        let mut cy = flow.y;
        let mut row_idx = 0usize;
        let mut row_started = false;

        for (hit_id, label, style) in items {
            let w = pill_width(self.theme, label, flow.font_px, 16.0, 34.0, flow.max_w);
            if row_started && cx + w > flow.x + flow.max_w + 0.5 {
                row_idx += 1;
                if row_idx >= flow.max_rows {
                    break;
                }
                cx = flow.x;
                cy += flow.row_h + ROW_GAP;
                row_started = false;
            }
            if cy + flow.row_h > flow.max_y + 0.5 {
                break;
            }
            self.pill(
                [cx, cy, w, flow.row_h],
                Some(hit_id.clone()),
                label,
                flow.font_px,
                *style,
                0.18,
            );
            cx += w + CHIP_GAP;
            row_started = true;
        }

        if row_started || row_idx > 0 {
            (cy - flow.y) + flow.row_h
        } else {
            0.0
        }
    }

    pub(super) fn finish(self) -> UiDrawList {
        self.canvas.finish()
    }
}

pub(super) fn pill_width(
    theme: &ThemeTokens,
    label: &str,
    font_px: f32,
    pad_x: f32,
    min_w: f32,
    max_w: f32,
) -> f32 {
    (theme.text_width(label, font_px) + pad_x)
        .clamp(min_w.min(max_w), max_w.max(min_w.min(max_w)))
        .min(max_w)
}

pub(super) fn measure_wrapped_height(
    widths: &[f32],
    max_w: f32,
    row_h: f32,
    gap_x: f32,
    gap_y: f32,
    max_rows: usize,
) -> f32 {
    if widths.is_empty() || max_rows == 0 || max_w <= 12.0 {
        return 0.0;
    }
    let mut cx = 0.0_f32;
    let mut rows = 1usize;
    let mut row_started = false;
    for &raw_w in widths {
        let w = raw_w.min(max_w);
        if row_started && cx + w > max_w + 0.5 {
            if rows >= max_rows {
                break;
            }
            rows += 1;
            cx = 0.0;
        }
        cx += w + gap_x;
        row_started = true;
    }
    rows as f32 * row_h + (rows.saturating_sub(1)) as f32 * gap_y
}

pub(super) fn host_pill_label(choice: &SpawnHostChoice, mode: SpawnMode) -> String {
    let name = if choice.host.trim().is_empty() {
        "host"
    } else {
        choice.host.trim()
    };
    if !choice.online {
        if choice.is_local {
            format!("{name} (local · offline)")
        } else {
            format!("{name} (offline)")
        }
    } else {
        let mut out = if choice.is_local {
            format!("{name} (local)")
        } else {
            name.to_owned()
        };
        if mode == SpawnMode::Agent && choice.roster_count > 0 {
            out.push_str(&format!(" · {}", choice.roster_count));
        }
        out
    }
}

pub(super) fn resolve_pick_kinds(model: &SpawnModalModel) -> Vec<String> {
    let filtered: Vec<String> = model
        .pick_kinds
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if filtered.is_empty() {
        default_pick_kinds()
    } else {
        filtered
    }
}

pub(super) fn effort_is_active(selected_effort: Option<&str>, level: &str) -> bool {
    let trimmed = selected_effort.map(str::trim).filter(|s| !s.is_empty());
    if level.eq_ignore_ascii_case("default") {
        trimmed.is_none_or(|s| s.eq_ignore_ascii_case("default"))
    } else {
        trimmed.is_some_and(|s| s.eq_ignore_ascii_case(level))
    }
}

pub(super) fn checkbox_label(checked: bool, text: &str) -> String {
    join_prefix_str(if checked { "[✓] " } else { "[ ] " }, text)
}
