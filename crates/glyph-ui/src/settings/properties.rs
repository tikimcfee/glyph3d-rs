//! Typed property row controls, steppers, and inline HSV+A color picker tray for Settings.

use super::layout::{PROPERTY_ROW_H, RESET_W, ROW_PAD};
use super::model::{SettingsColorPickerModel, SettingsPropertyRow, SettingsPropertyValue};
use super::painter::{Look, Painter};
use crate::draw::{clean_color, text_y_centered};
use crate::theme::Color;

/// One HSV+A gradient slider channel inside the expanded color picker tray.
struct ColorChannelSlider {
    id: char,
    label: &'static str,
    fraction: f32,
    readout: String,
    segments: usize,
}

impl ColorChannelSlider {
    fn sample_color(&self, u: f32, h_deg: f32, sat: f32, val: f32) -> Color {
        match self.id {
            'h' => Color::from_hsv(u * 360.0, 0.85, 0.92, 1.0),
            's' => Color::from_hsv(h_deg, u, val.max(0.25), 1.0),
            'v' => Color::from_hsv(h_deg, sat, u, 1.0),
            _ => {
                let base = Color::from_hsv(h_deg, sat, val, 1.0).0;
                let bg = 0.14 * (1.0 - u);
                Color([base[0] * u + bg, base[1] * u + bg, base[2] * u + bg, 1.0])
            }
        }
    }
}

impl Painter<'_> {
    /// One property: label and description on the left, its control and reset on the right.
    pub(super) fn property_row(
        &mut self,
        rect: [f32; 4],
        row: &SettingsPropertyRow,
        category: &str,
        picker: Option<&SettingsColorPickerModel>,
    ) {
        let t = self.theme;
        let (editing, has_error) = row.value.edit_state();
        let (fill, outline) = if has_error {
            (t.border_urgent.with_alpha(0.12), (t.border_urgent, 1.5))
        } else if editing || picker.is_some() {
            (t.bg_selected.with_alpha(0.45), (t.border_focused, 1.5))
        } else {
            (
                t.bg_raised.with_alpha(0.82),
                (t.border_subtle.with_alpha(0.75), 1.0),
            )
        };
        self.outlined(rect, fill, outline, t.radius_sm, 0.1);

        let head_h = if picker.is_some() {
            PROPERTY_ROW_H.min(rect[3])
        } else {
            rect[3]
        };
        let w = 166.0_f32.min((rect[2] * 0.42).max(96.0));
        let h = 26.0_f32.min(head_h - 12.0);
        let y = rect[1] + (head_h - h) * 0.5;
        let reset_x = rect[0] + rect[2] - ROW_PAD - RESET_W;
        let x = reset_x - 6.0 - w;
        if row.modified {
            let id = format!("settings:prop:reset:{}", row.key);
            self.reset_button([reset_x, y, RESET_W, h], &id);
        }
        self.property_control([x, y, w, h], row);
        let left_w = (x - rect[0] - ROW_PAD - 10.0).max(0.0);
        if left_w > 24.0 {
            self.property_label([rect[0] + ROW_PAD, rect[1]], left_w, row, category);
        }
        if let Some(p) = picker {
            self.color_picker_tray([rect[0], rect[1] + head_h, rect[2], rect[3] - head_h], p);
        }
    }

    /// Inline HSV+A sliders and curated preset swatches expanded below a color property row.
    fn color_picker_tray(&mut self, area: [f32; 4], picker: &SettingsColorPickerModel) {
        if area[3] < 40.0 || area[2] < 120.0 {
            return;
        }
        let t = self.theme;
        let x0 = area[0] + ROW_PAD;
        let w = (area[2] - ROW_PAD * 2.0).max(40.0);
        // Subtle hairline divider between header and picker tray.
        if let Some(sep) = self.clip([x0, area[1], w, 1.0]) {
            self.flat(sep, t.border_subtle.with_alpha(0.45), 0.0, 0.14);
        }
        let [h_deg, sat, val] = picker.hsv;
        let alpha = clean_color(picker.rgba)[3];
        let label_w = 18.0;
        let readout_w = 40.0;
        let track_x = x0 + label_w;
        let track_w = (w - label_w - readout_w - 8.0).max(24.0);
        let row_h = 18.0;
        let slider_gap = 4.0;
        let mut y = area[1] + 8.0;
        let channels = [
            ColorChannelSlider {
                id: 'h',
                label: "H",
                fraction: (h_deg / 360.0).clamp(0.0, 1.0),
                readout: format!("{:.0}°", h_deg.round()),
                segments: 18,
            },
            ColorChannelSlider {
                id: 's',
                label: "S",
                fraction: sat.clamp(0.0, 1.0),
                readout: format!("{:.0}%", (sat * 100.0).round()),
                segments: 12,
            },
            ColorChannelSlider {
                id: 'v',
                label: "V",
                fraction: val.clamp(0.0, 1.0),
                readout: format!("{:.0}%", (val * 100.0).round()),
                segments: 12,
            },
            ColorChannelSlider {
                id: 'a',
                label: "A",
                fraction: alpha.clamp(0.0, 1.0),
                readout: format!("{:.0}%", (alpha * 100.0).round()),
                segments: 10,
            },
        ];
        for channel in channels {
            let track = [track_x, y + 3.0, track_w, row_h - 6.0];
            self.text(
                [x0, text_y_centered([x0, y, label_w, row_h], self.tiny_px)],
                channel.label,
                t.text_muted,
                self.tiny_px,
                label_w,
                0.18,
            );
            let seg_w = track_w / channel.segments as f32;
            for i in 0..channel.segments {
                let u = (i as f32 + 0.5) / channel.segments as f32;
                let color = channel.sample_color(u, h_deg, sat, val);
                if let Some(sr) =
                    self.clip([track_x + i as f32 * seg_w, track[1], seg_w + 0.5, track[3]])
                {
                    self.flat(sr, color, 0.0, 0.15);
                }
            }
            self.outlined(
                track,
                Color([0.0; 4]),
                (t.border_subtle.with_alpha(0.7), 1.0),
                2.0,
                0.16,
            );
            // Knob indicator.
            let kx = (track_x + channel.fraction * track_w - 2.5)
                .clamp(track_x, track_x + track_w - 5.0);
            if let Some(knob) = self.clip([kx, track[1] - 2.0, 5.0, track[3] + 4.0]) {
                self.outlined(
                    knob,
                    t.text_primary,
                    (t.bg_bar.with_alpha(1.0), 1.0),
                    2.0,
                    0.22,
                );
            }
            self.hit(
                format!("settings:color:{}:{}", picker.key, channel.id),
                [track_x, y, track_w, row_h],
            );
            self.text(
                [
                    track_x + track_w + 6.0,
                    text_y_centered([0.0, y, readout_w, row_h], self.tiny_px),
                ],
                channel.readout,
                t.text_muted,
                self.tiny_px,
                readout_w,
                0.18,
            );
            y += row_h + slider_gap;
        }
        // Quick preset swatches row (1 tap to test backgrounds & accents).
        const SWATCHES: [(&str, u32); 10] = [
            ("0d1017", 0x0d1017),
            ("111827", 0x111827),
            ("18181b", 0x18181b),
            ("1c1917", 0x1c1917),
            ("0f1f1a", 0x0f1f1a),
            ("1e1b2e", 0x1e1b2e),
            ("e8edf7", 0xe8edf7),
            ("75b3f2", 0x75b3f2),
            ("f57057", 0xf57057),
            ("f2b046", 0xf2b046),
        ];
        let sw_y = y + 4.0;
        let sw_h = 18.0;
        let sw_gap = 6.0;
        let sw_w =
            ((w - sw_gap * (SWATCHES.len() as f32 - 1.0)) / SWATCHES.len() as f32).clamp(8.0, 28.0);
        for (i, (hex, rgb)) in SWATCHES.iter().enumerate() {
            let sx = x0 + i as f32 * (sw_w + sw_gap);
            if sx + sw_w > x0 + w + 0.5 {
                break;
            }
            if let Some(rect) = self.clip([sx, sw_y, sw_w, sw_h]) {
                self.outlined(
                    rect,
                    Color::rgb_hex(*rgb, 1.0),
                    (t.border_subtle.with_alpha(0.8), 1.0),
                    3.0,
                    0.16,
                );
                self.hit(format!("settings:color:{}:swatch:{hex}", picker.key), rect);
            }
        }
    }

    /// A toggle, a `< value >` or `- value +` stepper, or a color swatch with its hex field.
    fn property_control(&mut self, rect: [f32; 4], row: &SettingsPropertyRow) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let [x, y, w, h] = rect;
        let id = |verb: &str| format!("settings:prop:{verb}:{}", row.key);
        let (editing, has_error) = row.value.edit_state();
        let (border, border_width) = if has_error {
            (t.border_urgent, 1.5)
        } else if editing {
            (t.accent, 1.5)
        } else {
            (t.border_subtle, 1.0)
        };
        let field = Look::new(t.bg_panel, border, border_width, t.text_primary);
        match &row.value {
            SettingsPropertyValue::Bool { value } => {
                let (label, look) = if *value {
                    (
                        "ON",
                        Look::new(t.bg_selected, t.accent, 1.5, t.text_primary),
                    )
                } else {
                    (
                        "OFF",
                        Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_muted),
                    )
                };
                let toggle_w = 74.0_f32.min(w);
                let toggle = [x + w - toggle_w, y, toggle_w, h];
                self.button(toggle, label, &id("toggle"), look, tiny_px, 0.16);
            }
            SettingsPropertyValue::Enum { value } => {
                let parts = [
                    ("<", id("prev")),
                    (value.as_str(), id("next")),
                    (">", id("next")),
                ];
                self.stepper(rect, parts, field, tiny_px);
            }
            SettingsPropertyValue::Float { display, unit, .. } => {
                let suffix = if editing { "|" } else { unit };
                let value = format!("{display}{suffix}");
                let parts = [
                    ("-", id("dec")),
                    (value.as_str(), id("edit")),
                    ("+", id("inc")),
                ];
                self.stepper(rect, parts, field, self.small_px);
            }
            SettingsPropertyValue::Color { rgba, hex, .. } => {
                const SWATCH_W: f32 = 28.0;
                if let Some(swatch) = self.clip([x, y, SWATCH_W, h]) {
                    let fill = Color(clean_color(*rgba));
                    self.outlined(swatch, fill, (t.border_subtle, 1.25), t.radius_sm, 0.16);
                    self.hit(id("picker"), swatch);
                }
                let value = format!("{hex}{}", if editing { "|" } else { "" });
                let hex_w = (w - SWATCH_W - 6.0).max(40.0);
                let hex_rect = [x + SWATCH_W + 6.0, y, hex_w, h];
                self.button(hex_rect, &value, &id("edit"), field, tiny_px, 0.16);
            }
        }
    }

    /// Three `(label, hit id)` buttons: a step, the value styled as `field`, a step.
    fn stepper(
        &mut self,
        [x, y, w, h]: [f32; 4],
        [less, value, more]: [(&str, String); 3],
        field: Look,
        step_px: f32,
    ) {
        const STEP_W: f32 = 24.0;
        let t = self.theme;
        let step = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary);
        let value_w = (w - STEP_W * 2.0 - 8.0).max(24.0);
        let more_x = x + STEP_W + value_w + 8.0;
        self.button([x, y, STEP_W, h], less.0, &less.1, step, step_px, 0.16);
        let value_rect = [x + STEP_W + 4.0, y, value_w, h];
        self.button(value_rect, value.0, &value.1, field, self.tiny_px, 0.16);
        self.button([more_x, y, STEP_W, h], more.0, &more.1, step, step_px, 0.16);
    }

    /// Changed dot, category tag and label, with the description below.
    fn property_label(
        &mut self,
        [left, top]: [f32; 2],
        width: f32,
        row: &SettingsPropertyRow,
        category: &str,
    ) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let (mut x, mut room, mut color) = (left, width, t.text_primary);
        if row.modified {
            if let Some(dot) = self.clip([x, top + 11.0, 5.0, 5.0]) {
                self.flat(dot, t.accent, 2.5, 0.18);
            }
            x += 9.0;
            room = (room - 9.0).max(0.0);
            color = t.accent;
        }
        if !category.is_empty() && room > 110.0 {
            let tag_w = self.badge([x, top + 7.0], category);
            x += tag_w + 6.0;
            room = (room - tag_w - 6.0).max(0.0);
        }
        self.text([x, top + 8.0], &row.label, color, self.small_px, room, 0.18);
        self.text(
            [left, top + 28.0],
            &row.description,
            t.text_muted,
            tiny_px,
            width,
            0.18,
        );
    }
}
