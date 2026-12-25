//! Right-pane viewport orchestration, subsection dividers, keybinding recorder, and keybind rows.

use super::layout::{
    layout_pane_entries, show_subsection_headers, LayoutEntry, CONTENT_GAP, CONTENT_PAD,
    RECORDER_BANNER_H, RESET_W, ROW_PAD, SEARCH_BAR_H, SECTION_HEADER_H,
};
use super::model::{
    SettingsKeybindRow, SettingsModel, SettingsPaneContent, SettingsRecorderModel,
    SettingsSearchItem,
};
use super::painter::{Look, Painter};
use crate::draw::{approx_text_width, clip_to_bounds, text_y_centered};
use crate::scroll::SCROLLBAR_GUTTER_PX;

impl Painter<'_> {
    /// Right pane: search bar, section header, recorder, then GPU-clipped pixel-scrolled rows.
    pub(super) fn content(&mut self, pane: [f32; 4], model: &SettingsModel) {
        self.flat(pane, self.theme.bg_panel.with_alpha(1.0), 0.0, 0.04);
        let x = pane[0] + CONTENT_PAD;
        let w = (pane[2] - CONTENT_PAD * 2.0).max(0.0);
        let mut y = pane[1] + CONTENT_PAD;
        let bottom = pane[1] + pane[3] - CONTENT_PAD;

        let (recorder, total) = match &model.pane {
            SettingsPaneContent::Keybindings { recorder, rows } => (recorder.as_ref(), rows.len()),
            SettingsPaneContent::Properties { rows } => (None, rows.len()),
            SettingsPaneContent::SearchResults { recorder, rows } => {
                (recorder.as_ref(), rows.len())
            }
        };
        let is_search = matches!(model.pane, SettingsPaneContent::SearchResults { .. });
        let grouped = show_subsection_headers(model);

        if y + SEARCH_BAR_H <= bottom && w > 40.0 {
            self.search_bar([x, y, w, SEARCH_BAR_H], &model.search);
            y += SEARCH_BAR_H + CONTENT_GAP;
        }
        if y + SECTION_HEADER_H <= bottom && w > 20.0 {
            self.section_header([x, y, w, SECTION_HEADER_H], model, total);
            y += SECTION_HEADER_H + CONTENT_GAP;
        }
        if let Some(recorder) = recorder {
            if y + RECORDER_BANNER_H <= bottom && w > 60.0 {
                self.recorder_banner([x, y, w, RECORDER_BANNER_H], recorder);
                y += RECORDER_BANNER_H + CONTENT_GAP;
            }
        }
        let vp_h = (bottom - y).max(0.0);
        if vp_h <= 2.0 || w <= 4.0 {
            return;
        }
        let Some(vp) = clip_to_bounds([x, y, w, vp_h], self.canvas.bounds()) else {
            return;
        };

        if total == 0 && (is_search || !model.search.query.trim().is_empty()) {
            self.no_matches(vp);
            return;
        }

        let (spans, content_height) = layout_pane_entries(model);
        let max_scroll = (content_height - vp[3]).max(0.0);
        let scroll = if model.scroll_px.is_finite() {
            model.scroll_px.clamp(0.0, max_scroll)
        } else {
            0.0
        };
        let has_scrollbar = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 80.0;
        let row_w = (vp[2]
            - if has_scrollbar {
                SCROLLBAR_GUTTER_PX
            } else {
                0.0
            })
        .max(0.0);

        let first = spans.partition_point(|s| s.y1 <= scroll - 2.0);
        let max_y_local = scroll + vp[3] + 2.0;
        let end = first + spans[first..].partition_point(|s| s.y0 < max_y_local);
        let visible = &spans[first..end];

        self.begin_clip(vp, visible.len());
        for span in visible {
            let sy0 = vp[1] + span.y0 - scroll;
            let sh = (span.y1 - span.y0).max(0.0);
            let rect = [vp[0], sy0, row_w, sh];
            match &span.entry {
                LayoutEntry::Subheader(title) => {
                    self.subsection_header(rect, title);
                }
                LayoutEntry::Row(idx) => match &model.pane {
                    SettingsPaneContent::Keybindings { rows, .. } => {
                        self.keybind_row(rect, &rows[*idx], !grouped);
                    }
                    SettingsPaneContent::Properties { rows } => {
                        let row = &rows[*idx];
                        let picker = model.color_picker.as_ref().filter(|p| p.key == row.key);
                        self.property_row(rect, row, "", picker);
                    }
                    SettingsPaneContent::SearchResults { rows, .. } => match &rows[*idx] {
                        SettingsSearchItem::Keybind(row) => self.keybind_row(rect, row, true),
                        SettingsSearchItem::Property { category, row } => {
                            let picker = model.color_picker.as_ref().filter(|p| p.key == row.key);
                            self.property_row(rect, row, category, picker);
                        }
                    },
                },
            }
        }
        self.end_clip();

        if has_scrollbar {
            let _ = self
                .canvas
                .paint_scrollbar(vp, content_height, scroll, self.theme, 0.28);
        }
    }

    /// Calm uppercase muted subsection divider rendered inside the scrolled viewport.
    fn subsection_header(&mut self, rect: [f32; 4], title: &str) {
        let (t, tiny_px) = (self.theme, self.tiny_px);
        let heading = title.trim().to_ascii_uppercase();
        if heading.is_empty() || rect[2] <= 16.0 {
            return;
        }
        let label_w = approx_text_width(&heading, tiny_px);
        let max_w = (rect[2] - 8.0).max(0.0);
        self.text(
            [rect[0] + 2.0, text_y_centered(rect, tiny_px)],
            heading,
            t.text_muted.with_alpha(0.78),
            tiny_px,
            max_w,
            0.16,
        );
        let rule_x = rect[0] + label_w.min(max_w) + 10.0;
        let rule_w = (rect[0] + rect[2] - rule_x).max(0.0);
        if rule_w > 12.0 {
            let rule_y = rect[1] + rect[3] * 0.5;
            self.flat(
                [rule_x, rule_y, rule_w, 1.0],
                t.border_subtle.with_alpha(0.32),
                0.0,
                0.12,
            );
        }
    }

    /// Live recording: what is being bound, its buttons, the held modifiers and the chord so far.
    fn recorder_banner(&mut self, rect: [f32; 4], rec: &SettingsRecorderModel) {
        const PAD: f32 = 10.0;
        const CAP_H: f32 = 28.0;
        let Some(banner) = self.clip(rect) else {
            return;
        };
        let (t, small_px, tiny_px) = (self.theme, self.small_px, self.tiny_px);
        self.outlined(
            banner,
            t.bg_selected.with_alpha(0.55),
            (t.accent, 1.5),
            t.radius_sm,
            0.15,
        );

        let top = banner[1] + 8.0;
        let mut right = banner[0] + banner[2] - PAD;
        let quiet = Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_muted);
        let apply = Look::new(t.accent.with_alpha(0.32), t.accent, 1.5, t.text_primary);
        let buttons = [
            ("Cancel", "settings:kb:cancel", quiet),
            ("Unbind", "settings:kb:unbind", quiet),
            ("Apply", "settings:kb:confirm", apply),
        ];
        for (label, id, look) in &buttons[..if rec.can_confirm { 3 } else { 2 }] {
            self.button(
                [right - 58.0, top, 58.0, 22.0],
                label,
                id,
                *look,
                tiny_px,
                0.2,
            );
            right -= 58.0 + 6.0;
        }
        let heading = format!("RECORDING: {}", rec.action_label);
        let heading_max = (right - banner[0] - PAD).max(20.0);
        self.text(
            [banner[0] + PAD, top + 3.0],
            heading,
            t.accent,
            small_px,
            heading_max,
            0.22,
        );

        let y = banner[1] + 38.0;
        let mut x = banner[0] + PAD;
        let super_label = super_pill_label(cfg!(target_os = "macos"));
        for (label, held, w) in [
            ("Ctrl", rec.ctrl_held, 44.0),
            ("Alt", rec.alt_held, 38.0),
            ("Shift", rec.shift_held, 48.0),
            (super_label, rec.super_held, 52.0),
        ] {
            let (fill, outline, color) = if held {
                (t.accent.with_alpha(0.34), (t.accent, 1.5), t.text_primary)
            } else {
                let outline = (t.border_subtle.with_alpha(0.7), 1.0);
                (t.bg_panel, outline, t.text_muted.with_alpha(0.65))
            };
            if let Some(cap) = self.clip([x, y, w, CAP_H]) {
                self.outlined(cap, fill, outline, t.radius_sm, 0.2);
                self.centered(cap, label, color, 6.0, 0.24);
            }
            x += w + 5.0;
        }

        let chord_w = (banner[0] + banner[2] - PAD - x - 4.0).max(0.0);
        if chord_w <= 36.0 {
            return;
        }
        if let Some(chord) = self.clip([x + 4.0, y, chord_w, CAP_H]) {
            let has_key = rec.key_label.is_some();
            let any_held = rec.ctrl_held || rec.alt_held || rec.shift_held || rec.super_held;
            let outline = if has_key {
                (t.border_focused, 1.5)
            } else {
                (t.border_subtle, 1.0)
            };
            self.outlined(chord, t.bg_panel, outline, t.radius_sm, 0.2);
            let live = has_key || any_held;
            let color = if live { t.text_primary } else { t.text_muted };
            let pos = [chord[0] + 8.0, text_y_centered(chord, small_px)];
            let max_width = (chord[2] - 14.0).max(0.0);
            self.text(pos, &rec.live_preview, color, small_px, max_width, 0.24);
        }
    }

    /// One keybinding: optional group badge, label and description on the left, chord and reset on right.
    fn keybind_row(&mut self, rect: [f32; 4], row: &SettingsKeybindRow, show_group_badge: bool) {
        let (t, small_px, tiny_px) = (self.theme, self.small_px, self.tiny_px);
        let conflicts = row.conflict_label.is_some();
        let (fill, outline) = if row.recording {
            (t.bg_selected, (t.accent, 1.5))
        } else if conflicts {
            (t.border_urgent.with_alpha(0.14), (t.border_urgent, 1.25))
        } else {
            (
                t.bg_raised.with_alpha(0.82),
                (t.border_subtle.with_alpha(0.75), 1.0),
            )
        };
        self.outlined(rect, fill, outline, t.radius_sm, 0.1);

        let chord_w = (rect[2] * 0.30).clamp(112.0, 174.0);
        let h = 26.0_f32.min(rect[3] - 10.0);
        let y = rect[1] + (rect[3] - h) * 0.5;
        let reset_x = rect[0] + rect[2] - ROW_PAD - RESET_W;
        let chord_x = reset_x - 6.0 - chord_w;
        if row.modified {
            let id = format!("settings:kb:reset:{}", row.action_id);
            self.reset_button([reset_x, y, RESET_W, h], &id);
        }
        let look = if row.recording {
            Look::new(t.accent.with_alpha(0.28), t.accent, 1.25, t.text_primary)
        } else if conflicts {
            Look::new(t.bg_panel, t.border_urgent, 1.25, t.border_urgent)
        } else if row.modified {
            Look::new(
                t.bg_selected.with_alpha(0.75),
                t.border_focused,
                1.25,
                t.text_primary,
            )
        } else {
            Look::new(t.bg_panel, t.border_subtle, 1.0, t.text_primary)
        };
        let id = format!("settings:kb:rec:{}", row.action_id);
        self.button(
            [chord_x, y, chord_w, h],
            &row.binding,
            &id,
            look,
            tiny_px,
            0.16,
        );

        let left_w = (chord_x - rect[0] - ROW_PAD - 10.0).max(0.0);
        if left_w <= 24.0 {
            return;
        }
        let mut x = rect[0] + ROW_PAD;
        let top = rect[1] + 7.0;
        if show_group_badge && !row.group.is_empty() && left_w > 120.0 {
            x += self.badge([x, top], &row.group) + 6.0;
        }
        let label_max = (chord_x - x - 10.0).max(0.0);
        if label_max > 8.0 {
            self.text(
                [x, top + 1.0],
                &row.label,
                t.text_primary,
                small_px,
                label_max,
                0.18,
            );
        }
        let (detail, color) = match &row.conflict_label {
            Some(other) => (format!("Conflict with {other}"), t.border_urgent),
            None => (row.description.clone(), t.text_muted),
        };
        self.text(
            [rect[0] + ROW_PAD, rect[1] + 27.0],
            detail,
            color,
            tiny_px,
            left_w,
            0.18,
        );
    }
}

/// Platform-appropriate ASCII label for the 4th live modifier keycap pill
/// (`"Cmd"` on macOS, `"Super"` on Linux and other platforms).
#[must_use]
pub const fn super_pill_label(is_macos: bool) -> &'static str {
    if is_macos {
        "Cmd"
    } else {
        "Super"
    }
}
