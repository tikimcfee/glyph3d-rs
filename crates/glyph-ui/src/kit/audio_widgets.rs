//! Lean pure-SDF audio and parameter widgets (`Slider`, `Knob`, `Waveform`, `LevelMeter`).
//!
//! Built directly on [`Canvas`] with zero internal clip regions so every control composes cleanly
//! inside [`Canvas::scroll_box`] and passes strict + two-tier WCAG contrast auditing across all 12
//! curated themes.

use std::f32::consts::PI;

use crate::draw::text_y_centered;
use crate::kit::canvas::Canvas;
use crate::kit::layout_helpers::RowCursor;
use crate::kit::style::{
    calibrate_over_fill, rich_button_fill, SemanticColors, BUTTON_INK_LIGHT, WCAG_AA_TEXT_RATIO,
};
use crate::kit::z;

const SLIDER_PAD_X: f32 = 8.0;
const WAVEFORM_PAD_X: f32 = 6.0;
const WAVEFORM_MAX_BARS: usize = 256;
const KNOB_DRAG_RANGE_PX: f32 = 160.0;
const KNOB_FINE_MULT: f32 = 0.2;
const KNOB_ARC_TICKS: usize = 11;

/// Compute normalized `0.0..=1.0` slider value from a surface-local pointer `x` inside `rect`.
#[must_use]
pub fn slider_norm_from_x(rect: [f32; 4], x: f32) -> f32 {
    if !x.is_finite() || rect.iter().any(|v| !v.is_finite()) || rect[2] <= 0.0 {
        return 0.0;
    }
    let track_x = rect[0] + SLIDER_PAD_X;
    let track_w = (rect[2] - SLIDER_PAD_X * 2.0).max(1.0);
    ((x - track_x) / track_w).clamp(0.0, 1.0)
}

/// Apply vertical pointer drag `delta_y` (`< 0` = upward = increase value) to a normalized knob
/// value in `0.0..=1.0`. Holding `Shift` (`fine == true`) applies `0.2x` precision scaling.
#[must_use]
pub fn knob_step_from_drag(norm: f32, delta_y: f32, fine: bool) -> f32 {
    let base = if norm.is_finite() {
        norm.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if !delta_y.is_finite() || delta_y == 0.0 {
        return base;
    }
    let mult = if fine { KNOB_FINE_MULT } else { 1.0 };
    (base - (delta_y / KNOB_DRAG_RANGE_PX) * mult).clamp(0.0, 1.0)
}

/// Compute normalized `0.0..=1.0` scrub position from a surface-local pointer `x` inside a
/// [`Canvas::waveform`] `rect`.
#[must_use]
pub fn waveform_pos_from_x(rect: [f32; 4], x: f32) -> f32 {
    if !x.is_finite() || rect.iter().any(|v| !v.is_finite()) || rect[2] <= 0.0 {
        return 0.0;
    }
    let inner_x = rect[0] + WAVEFORM_PAD_X;
    let inner_w = (rect[2] - WAVEFORM_PAD_X * 2.0).max(1.0);
    ((x - inner_x) / inner_w).clamp(0.0, 1.0)
}

#[inline]
fn clamp_unit(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

impl Canvas<'_> {
    /// Audio Widget #1 — `Slider`: horizontal parameter slider with top label/value readout,
    /// filled track, circular thumb handle, hover/active styling, and full-rect drag hit box.
    pub fn slider(
        &mut self,
        rect: [f32; 4],
        hit_id: &str,
        label: &str,
        norm_0_1: f32,
        value_text: &str,
        active: bool,
    ) -> Option<[f32; 4]> {
        let norm = clamp_unit(norm_0_1);
        let hovered = self.is_hovered(hit_id);
        let fill = if active {
            self.theme.bg_raised.with_alpha(0.95)
        } else if hovered {
            self.theme.bg_raised.with_alpha(0.82)
        } else {
            self.theme.bg_raised.with_alpha(0.60)
        };
        let border = if active {
            self.theme.border_focused
        } else if hovered {
            self.theme.border_focused.with_alpha(0.65)
        } else {
            self.theme.border_subtle.with_alpha(0.55)
        };
        let r = self.boxed(
            rect,
            fill,
            border,
            if active { 1.5 } else { 1.0 },
            self.theme.radius_sm,
            z::CONTROL,
        )?;
        self.hit(hit_id, r);

        // Top readout row: label left, formatted value right.
        let hdr_h = (self.small_px + 4.0).min((r[3] - 14.0).max(0.0));
        if hdr_h >= self.tiny_px {
            let hdr_rect = [r[0], r[1] + 2.0, r[2], hdr_h];
            let mut row = RowCursor::new(hdr_rect, SLIDER_PAD_X);
            if !value_text.is_empty() {
                let vw = self
                    .theme
                    .text_width(value_text, self.tiny_px)
                    .ceil()
                    .min((r[2] - SLIDER_PAD_X * 2.0) * 0.48);
                if let Some(vr) = row.take_right(vw, hdr_h, 6.0) {
                    let val_col = if active {
                        calibrate_over_fill(self.theme.accent, fill, self.theme, WCAG_AA_TEXT_RATIO)
                    } else {
                        self.theme.text_muted
                    };
                    self.text_right(
                        [vr[0], text_y_centered(vr, self.tiny_px)],
                        vr[2],
                        value_text,
                        val_col,
                        self.tiny_px,
                        z::CONTROL + 0.04,
                    );
                }
            }
            if !label.is_empty() {
                if let Some(lr) = row.take_remaining(hdr_h) {
                    self.text(
                        [lr[0], text_y_centered(lr, self.small_px)],
                        label,
                        self.theme.text_primary,
                        self.small_px,
                        lr[2],
                        z::CONTROL + 0.04,
                    );
                }
            }
        }

        // Bottom track + filled bar + thumb handle.
        let track_x = r[0] + SLIDER_PAD_X;
        let track_w = (r[2] - SLIDER_PAD_X * 2.0).max(0.0);
        if track_w >= 4.0 {
            let track_h = 6.0_f32.min((r[3] - hdr_h - 6.0).max(3.0));
            let track_band_y = r[1] + hdr_h + 2.0;
            let track_band_h = (r[1] + r[3] - track_band_y - 2.0).max(track_h);
            let track_y = track_band_y + (track_band_h - track_h) * 0.5;

            let _ = self.flat(
                [track_x, track_y, track_w, track_h],
                self.theme.bg_bar.with_alpha(1.0),
                track_h * 0.5,
                z::CONTROL + 0.02,
            );

            let fill_w = (track_w * norm).min(track_w);
            if fill_w > 0.5 {
                let _ = self.flat(
                    [track_x, track_y, fill_w.max(track_h.min(track_w)), track_h],
                    rich_button_fill(self.theme.accent, active || hovered),
                    track_h * 0.5,
                    z::CONTROL + 0.03,
                );
            }

            let thumb_d = (track_h + 6.0)
                .clamp(8.0, 14.0)
                .min(track_band_h)
                .min(track_w);
            if thumb_d > 0.5 && track_w > 1.0 {
                let thumb_cx = track_x + track_w * norm;
                let max_x = (track_x + track_w - thumb_d).max(track_x);
                let thumb_x = (thumb_cx - thumb_d * 0.5).clamp(track_x, max_x);
                let thumb_y = track_y + (track_h - thumb_d) * 0.5;
                let _ = self.boxed(
                    [thumb_x, thumb_y, thumb_d, thumb_d],
                    BUTTON_INK_LIGHT,
                    if active || hovered {
                        self.theme.accent
                    } else {
                        self.theme.border_subtle
                    },
                    1.5,
                    thumb_d * 0.5,
                    z::CONTROL + 0.05,
                );
            }
        }

        Some(r)
    }

    /// Audio Widget #2 — `Knob`: vertical-drag rotary parameter dial with plain human `label`,
    /// small real parameter `sublabel`, radial SDF arc ticks + linear bar readout, and `value_text`.
    #[expect(
        clippy::too_many_arguments,
        reason = "matches Stage 1b specification for Canvas::knob"
    )]
    pub fn knob(
        &mut self,
        rect: [f32; 4],
        hit_id: &str,
        label: &str,
        sublabel: &str,
        norm_0_1: f32,
        value_text: &str,
        active: bool,
    ) -> Option<[f32; 4]> {
        let norm = clamp_unit(norm_0_1);
        let hovered = self.is_hovered(hit_id);
        let fill = if active {
            self.theme.bg_raised.with_alpha(0.95)
        } else if hovered {
            self.theme.bg_raised.with_alpha(0.84)
        } else {
            self.theme.bg_raised.with_alpha(0.65)
        };
        let border = if active {
            self.theme.border_focused
        } else if hovered {
            self.theme.border_focused.with_alpha(0.65)
        } else {
            self.theme.border_subtle.with_alpha(0.55)
        };
        let r = self.boxed(
            rect,
            fill,
            border,
            if active { 1.5 } else { 1.0 },
            self.theme.radius_sm,
            z::CONTROL,
        )?;
        self.hit(hit_id, r);

        let pad_x = 6.0;
        let mut top_y = r[1] + 5.0;

        // Plain human parameter name.
        let label_h = self.small_px + 2.0;
        if !label.is_empty() && top_y + label_h < r[1] + r[3] - 4.0 {
            self.text_centered(
                [r[0], top_y, r[2], label_h],
                label,
                self.theme.text_primary,
                self.small_px,
                pad_x,
                z::CONTROL + 0.04,
            );
            top_y += label_h + 1.0;
        }

        // Small real parameter name sublabel (e.g. `cfg_weight`, `f0_shift`).
        let sub_h = self.tiny_px + 1.0;
        if !sublabel.is_empty() && r[3] >= 84.0 && top_y + sub_h + 32.0 < r[1] + r[3] {
            self.text_centered(
                [r[0], top_y, r[2], sub_h],
                sublabel,
                self.theme.text_muted,
                self.tiny_px,
                pad_x,
                z::CONTROL + 0.04,
            );
            top_y += sub_h + 2.0;
        }

        // Reserve bottom space for value text + slim arc/bar linear indicator.
        let val_h = if !value_text.is_empty() {
            self.tiny_px + 3.0
        } else {
            0.0
        };
        let bar_h = 4.0;
        let bottom_reserved = val_h + bar_h + 8.0;
        let val_y = r[1] + r[3] - val_h - 4.0;
        let bar_y = val_y - bar_h - 3.0;

        // Rotary dial + radial SDF arc ticks in the center band.
        let dial_band_h = (bar_y - top_y - 4.0).max(0.0);
        let max_dial_span = (r[2] - 16.0).min(dial_band_h);
        if max_dial_span >= 18.0 {
            let cx = r[0] + r[2] * 0.5;
            let cy = top_y + dial_band_h * 0.5;
            let ring_r = max_dial_span * 0.44;
            let dial_d = (max_dial_span * 0.64).max(12.0);
            let dial_r = dial_d * 0.5;

            // 11 radial SDF arc ticks from -135 deg to +135 deg (0 deg = straight up).
            let lit_ticks = (norm * (KNOB_ARC_TICKS as f32)).round() as usize;
            let tick_d = (max_dial_span * 0.075).clamp(2.5, 4.0);
            for i in 0..KNOB_ARC_TICKS {
                let frac = i as f32 / (KNOB_ARC_TICKS - 1) as f32;
                let deg = -135.0 + frac * 270.0;
                let rad = (deg - 90.0) * (PI / 180.0);
                let tx = cx + ring_r * rad.cos() - tick_d * 0.5;
                let ty = cy + ring_r * rad.sin() - tick_d * 0.5;
                let lit = i < lit_ticks || (norm > 0.0 && i == 0);
                let col = if lit {
                    self.theme.accent
                } else {
                    self.theme.border_subtle.with_alpha(0.45)
                };
                let _ = self.flat(
                    [tx, ty, tick_d, tick_d],
                    col,
                    tick_d * 0.5,
                    z::CONTROL + 0.02,
                );
            }

            // Central dial body.
            let _ = self.boxed(
                [cx - dial_r, cy - dial_r, dial_d, dial_d],
                self.theme.bg_bar.with_alpha(1.0),
                if active {
                    self.theme.accent
                } else {
                    self.theme.border_subtle.with_alpha(0.78)
                },
                1.5,
                dial_r,
                z::CONTROL + 0.03,
            );

            // Pointer dot on dial rim matching current normalized angle.
            let ptr_deg = -135.0 + norm * 270.0;
            let ptr_rad = (ptr_deg - 90.0) * (PI / 180.0);
            let ptr_d = (dial_d * 0.22).clamp(3.0, 5.5);
            let ptr_orbit = (dial_r - ptr_d * 0.9).max(2.0);
            let px = cx + ptr_orbit * ptr_rad.cos() - ptr_d * 0.5;
            let py = cy + ptr_orbit * ptr_rad.sin() - ptr_d * 0.5;
            let _ = self.flat(
                [px, py, ptr_d, ptr_d],
                if active {
                    BUTTON_INK_LIGHT
                } else {
                    self.theme.accent
                },
                ptr_d * 0.5,
                z::CONTROL + 0.05,
            );
        }

        // Linear progress bar readout below dial.
        if r[3] > bottom_reserved + 10.0 && bar_y > top_y {
            let bx = r[0] + pad_x + 2.0;
            let bw = (r[2] - (pad_x + 2.0) * 2.0).max(0.0);
            if bw >= 6.0 {
                let _ = self.flat(
                    [bx, bar_y, bw, bar_h],
                    self.theme.bg_bar.with_alpha(1.0),
                    bar_h * 0.5,
                    z::CONTROL + 0.02,
                );
                let fw = bw * norm;
                if fw > 0.5 {
                    let _ = self.flat(
                        [bx, bar_y, fw.max(bar_h.min(bw)), bar_h],
                        rich_button_fill(self.theme.accent, active || hovered),
                        bar_h * 0.5,
                        z::CONTROL + 0.03,
                    );
                }
            }
        }

        // Formatted value readout.
        if !value_text.is_empty() && val_y >= r[1] + 2.0 {
            let val_col = if active {
                calibrate_over_fill(self.theme.accent, fill, self.theme, WCAG_AA_TEXT_RATIO)
            } else {
                self.theme.text_primary
            };
            self.text_centered(
                [r[0], val_y, r[2], val_h],
                value_text,
                val_col,
                self.tiny_px,
                pad_x,
                z::CONTROL + 0.04,
            );
        }

        Some(r)
    }

    /// Audio Widget #3 — `Waveform`: symmetric vertical amplitude bars, center baseline, optional
    /// playhead hairline, and full-rect scrub hit box.
    pub fn waveform(
        &mut self,
        rect: [f32; 4],
        hit_id: &str,
        peaks_0_1: &[f32],
        playhead_0_1: Option<f32>,
    ) -> Option<[f32; 4]> {
        let hovered = self.is_hovered(hit_id);
        let r = self.boxed(
            rect,
            self.theme.bg_bar.with_alpha(0.96),
            if hovered {
                self.theme.border_focused.with_alpha(0.80)
            } else {
                self.theme.border_subtle.with_alpha(0.65)
            },
            1.0,
            self.theme.radius_sm,
            z::CONTROL,
        )?;
        self.hit(hit_id, r);

        let ix = r[0] + WAVEFORM_PAD_X;
        let iy = r[1] + 5.0;
        let iw = (r[2] - WAVEFORM_PAD_X * 2.0).max(0.0);
        let ih = (r[3] - 10.0).max(0.0);
        if iw <= 2.0 || ih <= 2.0 {
            return Some(r);
        }

        let mid_y = iy + ih * 0.5;
        let _ = self.flat(
            [ix, mid_y - 0.5, iw, 1.0],
            self.theme.border_subtle.with_alpha(0.40),
            0.0,
            z::CONTROL + 0.01,
        );

        let playhead = playhead_0_1.filter(|v| v.is_finite()).map(clamp_unit);

        if !peaks_0_1.is_empty() {
            let max_fit_bars = ((iw / 4.0).floor() as usize).clamp(1, WAVEFORM_MAX_BARS);
            let n_bars = peaks_0_1.len().min(max_fit_bars);
            let stride = iw / (n_bars as f32);
            let bar_w = (stride * 0.58).clamp(1.5, 4.0);
            let half_max = ih * 0.5;

            for i in 0..n_bars {
                let peak = if peaks_0_1.len() <= n_bars {
                    clamp_unit(peaks_0_1[i])
                } else {
                    let s0 = (i * peaks_0_1.len()) / n_bars;
                    let s1 = (((i + 1) * peaks_0_1.len()) / n_bars)
                        .max(s0 + 1)
                        .min(peaks_0_1.len());
                    peaks_0_1[s0..s1]
                        .iter()
                        .copied()
                        .map(clamp_unit)
                        .fold(0.0_f32, f32::max)
                };
                let bar_half = (peak * half_max).max(1.0);
                let bx = ix + (i as f32) * stride + (stride - bar_w) * 0.5;
                let norm_x = (i as f32 + 0.5) / (n_bars as f32);
                let col = match playhead {
                    Some(p) if norm_x <= p => self.theme.accent,
                    Some(_) => self.theme.accent.with_alpha(0.38),
                    None => self.theme.accent.with_alpha(0.82),
                };
                let _ = self.flat(
                    [bx, mid_y - bar_half, bar_w, bar_half * 2.0],
                    col,
                    (bar_w * 0.5).min(1.5),
                    z::CONTROL + 0.03,
                );
            }
        }

        if let Some(p) = playhead {
            let px = (ix + iw * p - 1.0).clamp(ix, ix + iw - 2.0);
            let _ = self.flat([px, iy, 2.0, ih], BUTTON_INK_LIGHT, 1.0, z::CONTROL + 0.06);
            if iw >= 8.0 && ih >= 10.0 {
                let cap_x = (px - 2.0).clamp(ix, ix + iw - 6.0);
                let _ = self.flat(
                    [cap_x, iy, 6.0, 3.0],
                    self.theme.accent,
                    1.0,
                    z::CONTROL + 0.07,
                );
            }
        }

        Some(r)
    }

    /// Audio Widget #4 — `LevelMeter`: green / amber / red metered fill (`0..0.65`, `0.65..0.85`,
    /// `0.85..1.0`) with optional peak hold marker, supporting both vertical and horizontal layouts.
    pub fn level_meter(
        &mut self,
        rect: [f32; 4],
        level_0_1: f32,
        peak_0_1: Option<f32>,
        vertical: bool,
    ) -> Option<[f32; 4]> {
        let level = clamp_unit(level_0_1);
        let peak = peak_0_1.filter(|v| v.is_finite()).map(clamp_unit);
        let sem = SemanticColors::from_theme(self.theme);

        let r = self.boxed(
            rect,
            self.theme.bg_bar.with_alpha(1.0),
            self.theme.border_subtle.with_alpha(0.60),
            1.0,
            2.0,
            z::CONTROL,
        )?;
        let ix = r[0] + 1.0;
        let iy = r[1] + 1.0;
        let iw = (r[2] - 2.0).max(0.0);
        let ih = (r[3] - 2.0).max(0.0);
        if iw <= 0.5 || ih <= 0.5 {
            return Some(r);
        }

        let zones = [
            (0.0_f32, 0.65_f32, sem.success),
            (0.65_f32, 0.85_f32, sem.warning),
            (0.85_f32, 1.0_f32, sem.danger),
        ];

        for (z_lo, z_hi, col) in zones {
            if level <= z_lo {
                break;
            }
            let hi = level.min(z_hi);
            let span = hi - z_lo;
            if span <= 1e-4 {
                continue;
            }
            let seg_rect = if vertical {
                let y_bot = iy + ih * (1.0 - z_lo);
                let y_top = iy + ih * (1.0 - hi);
                [ix, y_top, iw, (y_bot - y_top).max(0.0)]
            } else {
                let x_left = ix + iw * z_lo;
                let seg_w = iw * span;
                [x_left, iy, seg_w, ih]
            };
            let _ = self.flat(seg_rect, col, 1.0, z::CONTROL + 0.03);
        }

        if let Some(p) = peak {
            if p > 0.005 {
                let peak_col = if p >= 0.85 {
                    sem.danger
                } else if p >= 0.65 {
                    sem.warning
                } else {
                    sem.success
                };
                let marker_rect = if vertical {
                    let mh = 2.0_f32.min(ih);
                    let max_y = (iy + ih - mh).max(iy);
                    let py = (iy + ih * (1.0 - p) - mh * 0.5).clamp(iy, max_y);
                    [ix, py, iw, mh]
                } else {
                    let mw = 2.0_f32.min(iw);
                    let max_x = (ix + iw - mw).max(ix);
                    let px = (ix + iw * p - mw * 0.5).clamp(ix, max_x);
                    [px, iy, mw, ih]
                };
                let _ = self.flat(marker_rect, peak_col, 0.5, z::CONTROL + 0.05);
            }
        }

        Some(r)
    }
}
