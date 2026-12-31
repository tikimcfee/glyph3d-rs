//! Floating performance & live-reload HUD overlay (`Mod+F1`).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::draw::{
    clean_color, clip_to_bounds, intersect_rects, safe_border, safe_radius, text_y_centered,
    UiDrawList, UiDrawListWriter, UiRect,
};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// Data model for the native `glyph-ui` floating performance & live-reload HUD overlay (`Mod+F1`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerfHudModel {
    pub fps: f64,
    pub frame_p50_ms: f64,
    pub frame_p95_ms: f64,
    pub frame_max_ms: f64,
    pub jank20: u64,
    pub wake_hz: f64,
    pub phase_ms: Vec<(String, f64)>,
    pub gpu_passes_ms: Vec<(String, f64)>,
    pub rss_mib: f64,
    pub vram_used_mib: Option<f64>,
    pub vram_budget_mib: Option<f64>,
    pub window_count: usize,
    pub gpu_textures: usize,
    pub dmabuf_frames: u64,
    pub shm_frames: u64,
    pub config_gen: u64,
    pub shader_gen: u64,
    pub notices: Vec<(String, [f32; 4])>,
}

/// Width of the floating [`build_perf_hud`] card before clamping to the surface.
pub const PERF_HUD_WIDTH: f32 = 320.0;

/// A finite, non-negative `f64` (anything else reads as `0`).
#[inline]
fn finite_non_neg(v: f64) -> f64 {
    if v.is_finite() {
        v.max(0.0)
    } else {
        0.0
    }
}

/// Column coordinates shared across every row in the perf HUD card.
struct PerfRowColumns {
    pad: f32,
    inner_w: f32,
    row_h: f32,
    label_w: f32,
    bar_x: f32,
    bar_w: f32,
    bar_h: f32,
    bar_y_off: f32,
    value_x: f32,
    value_w: f32,
}

impl PerfRowColumns {
    fn new(card_w: f32, pad: f32, row_h: f32, small_px: f32, theme: &ThemeTokens) -> Self {
        let inner_w = (card_w - pad * 2.0).max(0.0);
        let label_w = (card_w * 0.38).max(0.0);
        let value_w = theme.text_width("000.00", small_px) + 4.0;
        let bar_h = (row_h * 0.45).max(2.0);
        let bar_y_off = (row_h - bar_h).max(0.0) * 0.5;
        let bar_w = (inner_w - 12.0 - label_w - value_w).max(0.0);
        let bar_x = pad + label_w + 6.0;
        let value_x = bar_x + bar_w + 6.0;
        Self {
            pad,
            inner_w,
            row_h,
            label_w,
            bar_x,
            bar_w,
            bar_h,
            bar_y_off,
            value_x,
            value_w,
        }
    }
}

/// Scoped card painter placing local rects inside the floating perf HUD card bounds, writing
/// directly into a reusable [`UiDrawListWriter`] without intermediate row or `String` allocations.
struct PerfHudPainter<'a, 'b> {
    writer: UiDrawListWriter<'b>,
    origin: (f32, f32),
    card: [f32; 4],
    theme: &'a ThemeTokens,
    font_px: f32,
    small_px: f32,
    row_step: f32,
    cursor_y: f32,
    remaining_rows: usize,
}

impl PerfHudPainter<'_, '_> {
    fn place(&self, local: [f32; 4]) -> Option<[f32; 4]> {
        intersect_rects(
            [
                local[0] + self.origin.0,
                local[1] + self.origin.1,
                local[2],
                local[3],
            ],
            self.card,
        )
    }

    fn text_str(&mut self, rect: [f32; 4], s: &str, color: [f32; 4], px: f32, z: f32) {
        if rect[2] > 4.0 {
            self.writer.push_text_str(
                [rect[0] + 2.0, text_y_centered(rect, px)],
                s,
                color,
                px,
                Some((rect[2] - 4.0).max(0.0)),
                z,
            );
        }
    }

    fn text_with(
        &mut self,
        rect: [f32; 4],
        color: [f32; 4],
        px: f32,
        z: f32,
        write_text: impl FnOnce(&mut String),
    ) {
        if rect[2] > 4.0 {
            self.writer.push_text_with(
                [rect[0] + 2.0, text_y_centered(rect, px)],
                color,
                px,
                Some((rect[2] - 4.0).max(0.0)),
                z,
                write_text,
            );
        }
    }

    fn draw_card_frame(&mut self) {
        self.writer.push_rect(UiRect {
            rect: self.card,
            fill: self.theme.bg_panel.with_alpha(0.92).0,
            border: self.theme.border_subtle.0,
            border_width: safe_border(1.0, self.card),
            radius: safe_radius(self.theme.radius_md, self.card),
            corners: 0,
            z: 0.0,
        });
    }

    fn draw_header(&mut self, pad: f32, inner_w: f32, card_w: f32, header_h: f32) {
        let close_w = (self.theme.text_width("[x]", self.font_px) + 10.0).min(card_w * 0.25);
        // Header row: `[title (Fill) | gap 6.0 | close (Fixed(close_w))]` inside `[pad, pad, inner_w, header_h]`.
        let title_w = (inner_w - 6.0 - close_w).max(0.0);
        if let Some(r) = self.place([pad, pad, title_w, header_h]) {
            self.text_str(r, "STAGE PERF", self.theme.accent.0, self.font_px, 0.2);
        }
        if let Some(r) = self.place([pad + title_w + 6.0, pad, close_w, header_h]) {
            self.writer.push_rect(UiRect {
                rect: r,
                fill: self.theme.bg_raised.0,
                border: self.theme.border_subtle.0,
                border_width: safe_border(1.0, r),
                radius: safe_radius(self.theme.radius_sm, r),
                corners: 0,
                z: 0.1,
            });
            self.text_str(r, "[x]", self.theme.text_muted.0, self.font_px, 0.2);
            self.writer.push_hit_str("close_perf_hud", r);
        }
    }

    fn next_row_y(&mut self) -> Option<f32> {
        if self.remaining_rows == 0 {
            return None;
        }
        self.remaining_rows -= 1;
        let y = self.cursor_y;
        self.cursor_y += self.row_step;
        Some(y)
    }

    fn draw_line_with(
        &mut self,
        cols: &PerfRowColumns,
        muted: bool,
        write_text: impl FnOnce(&mut String),
    ) {
        let Some(y) = self.next_row_y() else {
            return;
        };
        if let Some(r) = self.place([cols.pad, y, cols.inner_w, cols.row_h]) {
            let c = if muted {
                self.theme.text_muted.0
            } else {
                self.theme.text_primary.0
            };
            self.text_with(r, c, self.font_px, 0.2, write_text);
        }
    }

    fn draw_caption(&mut self, cols: &PerfRowColumns, caption: &str) {
        let Some(y) = self.next_row_y() else {
            return;
        };
        if let Some(r) = self.place([cols.pad, y, cols.inner_w, cols.row_h]) {
            self.text_str(r, caption, self.theme.text_muted.0, self.small_px, 0.2);
        }
    }

    fn draw_bar_section(&mut self, cols: &PerfRowColumns, entries: &[(String, f64)], gpu: bool) {
        if entries.is_empty() || self.remaining_rows == 0 {
            return;
        }
        let total: f64 = entries.iter().map(|(_, v)| finite_non_neg(*v)).sum();
        for (label, raw_v) in entries {
            let Some(y) = self.next_row_y() else {
                break;
            };
            let v = finite_non_neg(*raw_v);
            let fraction = if total > 0.0 {
                (v / total).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            if let Some(r) = self.place([cols.pad, y, cols.label_w, cols.row_h]) {
                self.text_str(r, label, self.theme.text_primary.0, self.small_px, 0.2);
            }
            if let Some(track) =
                self.place([cols.bar_x, y + cols.bar_y_off, cols.bar_w, cols.bar_h])
            {
                self.writer.push_rect(UiRect {
                    rect: track,
                    fill: self.theme.bg_raised.0,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: safe_radius(2.0, track),
                    corners: 0,
                    z: 0.1,
                });
                let fill_w = track[2] * fraction.clamp(0.0, 1.0);
                if fill_w > 0.5 {
                    let r = [track[0], track[1], fill_w, track[3]];
                    let c = if gpu {
                        self.theme.border_focused.0
                    } else {
                        self.theme.accent.0
                    };
                    self.writer.push_rect(UiRect {
                        rect: r,
                        fill: c,
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: safe_radius(2.0, r),
                        corners: 0,
                        z: 0.15,
                    });
                }
            }
            if let Some(r) = self.place([cols.value_x, y, cols.value_w, cols.row_h]) {
                self.text_with(r, self.theme.text_muted.0, self.small_px, 0.2, |buf| {
                    let _ = write!(buf, "{v:.2}");
                });
            }
        }
    }

    fn draw_notice(&mut self, cols: &PerfRowColumns, text: &str, color: [f32; 4]) {
        let Some(y) = self.next_row_y() else {
            return;
        };
        if let Some(row_r) = self.place([cols.pad, y, cols.inner_w, cols.row_h]) {
            let pill_w = (self.theme.text_width(text, self.small_px) + 12.0).min(row_r[2]);
            let r = [row_r[0], row_r[1], pill_w, row_r[3]];
            let color = clean_color(color);
            self.writer.push_rect(UiRect {
                rect: r,
                fill: [color[0], color[1], color[2], 0.28],
                border: [color[0], color[1], color[2], 1.0],
                border_width: safe_border(1.0, r),
                radius: safe_radius(self.theme.radius_sm, r),
                corners: 0,
                z: 0.1,
            });
            self.text_str(r, text, self.theme.text_primary.0, self.small_px, 0.2);
        }
    }

    fn finish(self) {
        self.writer.finish();
    }
}

/// Build the native `glyph-ui` floating performance & telemetry HUD card (`LayerZ::Overlay`) into
/// an existing [`UiDrawList`], reusing its backing `Vec` and `String` capacities across warm
/// frames for zero steady-state heap allocations.
pub fn build_perf_hud_into(
    model: &PerfHudModel,
    bounds: (f32, f32),
    theme: &ThemeTokens,
    out: &mut UiDrawList,
) {
    let bw = clean_non_neg(bounds.0);
    let bh = clean_non_neg(bounds.1);
    let margin = 12.0_f32;
    let top = margin;
    let card_w = PERF_HUD_WIDTH.min(bw - 2.0 * margin);
    let avail_h = bh - top - margin;
    if card_w < 48.0 || avail_h < 24.0 {
        out.reset_for_reuse(bw, bh);
        return;
    }

    let font_px = (clean_non_neg(theme.font_px).max(8.0) - 1.0).max(8.0);
    let small_px = (font_px - 1.5).max(8.0);
    let pad = clean_non_neg(theme.spacing).clamp(4.0, 12.0);
    let row_h = font_px + 6.0;
    let row_gap = 2.0_f32;

    let total_rows = 5
        + usize::from(!model.phase_ms.is_empty())
        + model.phase_ms.len()
        + usize::from(!model.gpu_passes_ms.is_empty())
        + model.gpu_passes_ms.len()
        + model.notices.len();

    // Keep the rows that fit under the header.
    let header_h = font_px + 10.0;
    let fixed_h = pad * 2.0 + header_h + row_gap;
    let fit = if avail_h > fixed_h {
        (((avail_h - fixed_h) + row_gap) / (row_h + row_gap)).floor() as usize
    } else {
        0
    };
    let draw_rows = total_rows.min(fit);
    let card_h = (fixed_h + draw_rows as f32 * (row_h + row_gap)).min(avail_h);
    let origin = (bw - margin - card_w, top);

    let Some(card) = clip_to_bounds([origin.0, origin.1, card_w, card_h], (bw, bh)) else {
        out.reset_for_reuse(bw, bh);
        return;
    };

    let bar_count = (model.phase_ms.len() + model.gpu_passes_ms.len()).min(draw_rows);
    let notice_count = model.notices.len().min(draw_rows);
    let mut writer = out.reuse_writer(bw, bh);
    writer.reserve(
        2 + bar_count * 2 + notice_count,
        2 + draw_rows + bar_count,
        1,
    );

    let cols = PerfRowColumns::new(card_w, pad, row_h, small_px, theme);
    let mut painter = PerfHudPainter {
        writer,
        origin,
        card,
        theme,
        font_px,
        small_px,
        row_step: row_h + row_gap,
        cursor_y: pad + header_h + row_gap,
        remaining_rows: draw_rows,
    };
    painter.draw_card_frame();
    painter.draw_header(pad, cols.inner_w, card_w, header_h);

    painter.draw_line_with(&cols, false, |buf| {
        let _ = write!(
            buf,
            "FPS {:.1}  jank20: {}  wake: {:.0}/s",
            finite_non_neg(model.fps),
            model.jank20,
            finite_non_neg(model.wake_hz)
        );
    });
    painter.draw_line_with(&cols, false, |buf| {
        let _ = write!(
            buf,
            "p50 {:.2}  p95 {:.2}  max {:.2} ms",
            finite_non_neg(model.frame_p50_ms),
            finite_non_neg(model.frame_p95_ms),
            finite_non_neg(model.frame_max_ms)
        );
    });
    if !model.phase_ms.is_empty() {
        painter.draw_caption(&cols, "CPU phases (ms)");
        painter.draw_bar_section(&cols, &model.phase_ms, false);
    }
    if !model.gpu_passes_ms.is_empty() {
        painter.draw_caption(&cols, "GPU passes (ms)");
        painter.draw_bar_section(&cols, &model.gpu_passes_ms, true);
    }
    painter.draw_line_with(&cols, true, |buf| {
        let _ = write!(buf, "RSS {:.0} MiB", finite_non_neg(model.rss_mib));
        if let Some(used) = model.vram_used_mib {
            match model.vram_budget_mib {
                Some(budget) => {
                    let _ = write!(
                        buf,
                        "  VRAM {:.0}/{:.0} MiB",
                        finite_non_neg(used),
                        finite_non_neg(budget)
                    );
                }
                None => {
                    let _ = write!(buf, "  VRAM {:.0} MiB", finite_non_neg(used));
                }
            }
        }
    });
    painter.draw_line_with(&cols, true, |buf| {
        let _ = write!(
            buf,
            "win: {}  tex: {}  dma: {}  shm: {}",
            model.window_count, model.gpu_textures, model.dmabuf_frames, model.shm_frames
        );
    });
    painter.draw_line_with(&cols, true, |buf| {
        let _ = write!(buf, "cfg#{}  shd#{}", model.config_gen, model.shader_gen);
    });
    for (text, color) in &model.notices {
        if painter.remaining_rows == 0 {
            break;
        }
        painter.draw_notice(&cols, text, *color);
    }
    painter.finish();
}

/// Build the native `glyph-ui` floating performance & telemetry HUD card (`LayerZ::Overlay`).
///
/// `bounds` is the whole HUD surface (the output, in logical px); the card floats in its
/// top-right corner with a 12 px margin, about
/// [`PERF_HUD_WIDTH`] wide and as tall as its rows (rows that do not fit are dropped). Rows:
/// header (`STAGE PERF` and the `close_perf_hud` `[x]` button), FPS/jank/wake summary, frame
/// time percentiles, one proportional bar per `phase_ms` entry, one per `gpu_passes_ms` entry
/// when there are any, RSS/VRAM, resource counts, live-reload generations, then every notice
/// as a highlighted pill. Every rect is finite, non-negative and inside `bounds`.
#[must_use]
pub fn build_perf_hud(model: &PerfHudModel, bounds: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let mut dl = UiDrawList::new(0.0, 0.0);
    build_perf_hud_into(model, bounds, theme, &mut dl);
    dl
}
