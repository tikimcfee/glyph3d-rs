//! The dock's fixed sections: header, notice, workspaces, controls, footer and resize edge.

use super::painter::{BoxStyle, Ink, Painter, TextStyle, BAR_H, SECTION_GAP};
use super::{DockSide, DockTab};
use crate::draw::{
    approx_text_width, clean_color, clip_to_bounds, join_prefix_str, join_prefix_u64,
    join_u64_suffix,
};
use crate::layout::clean_non_neg;
use crate::theme::Color;

const BUTTON_GAP: f32 = 5.0;
const CONTROL_H: f32 = 24.0;
const PILL_GAP: f32 = 4.0;

impl Painter<'_> {
    /// The panel behind everything, or `None` for a dock without an area. It is opaque because
    /// windows scroll under the dock: the HUD blends in linear light, so even 6% of a bright
    /// window shows through dark chrome as readable text.
    pub fn background(&mut self) -> Option<[f32; 4]> {
        let (w, h) = self.bounds;
        self.boxed(
            [0.0, 0.0, w, h],
            BoxStyle::flat(self.theme.bg_bar.with_alpha(1.0), 0.0, 0.0),
        )
    }

    /// Drag handle with the output's name, and the flip-side and collapse buttons.
    pub fn header(&mut self) {
        let h = 28.0_f32.min((self.max_y - self.y).max(0.0));
        if h < 12.0 || self.w < 24.0 {
            return;
        }
        let max_right = self.x + self.w;
        let left_edge = match self.model.side {
            DockSide::Left => clean_non_neg(self.model.traffic_light_inset).max(self.x),
            DockSide::Right => self.x,
        };
        let hx = left_edge.min(max_right);
        let hw = (max_right - hx).max(0.0);
        if hw < 24.0 {
            self.y += h + SECTION_GAP;
            return;
        }
        let t = self.theme;
        let style = if self.model.moving {
            BoxStyle {
                fill: t.bg_selected,
                border: t.accent.with_alpha(0.75),
                border_width: 1.0,
                radius: t.radius_sm,
                z: 0.08,
            }
        } else {
            BoxStyle::flat(t.bg_panel.with_alpha(0.60), t.radius_sm, 0.08)
        };
        if let Some(r) = self.boxed([hx, self.y, hw, h], style) {
            self.hit("dock:drag_move", r);
            self.header_contents(r);
        }
        self.y += h + SECTION_GAP;
    }

    fn header_contents(&mut self, r: [f32; 4]) {
        let button_h = (r[3] - 6.0).max(10.0);
        let button_y = r[1] + (r[3] - button_h) * 0.5;
        let button_w = 24.0_f32.min((r[2] * 0.24).max(12.0));
        let collapse_x = r[0] + r[2] - 4.0 - button_w;
        let flip_x = collapse_x - 4.0 - button_w;

        let title_w = ((flip_x - 6.0).max(r[0] + 4.0) - (r[0] + 6.0)).max(0.0);
        if title_w > 8.0 {
            self.header_title(r, title_w);
        }

        let (flip, collapse) = match self.model.side {
            DockSide::Left => ("->", "<<"),
            DockSide::Right => ("<-", ">>"),
        };
        for (x, id, label) in [
            (flip_x, "dock:flip_side", flip),
            (collapse_x, "dock:toggle_collapse", collapse),
        ] {
            if x >= r[0] + 2.0 {
                let rect = [x, button_y, button_w, button_h];
                self.button(rect, id, label, false, self.caption_px);
            }
        }
    }

    fn header_title(&mut self, r: [f32; 4], title_w: f32) {
        let output = &self.model.output_name;
        let integrated = self.model.side == DockSide::Left
            && clean_non_neg(self.model.traffic_light_inset) > 0.0;
        let (title, color) = if self.model.moving {
            ("MOVE L / R".to_owned(), self.theme.accent)
        } else if integrated {
            if !output.is_empty() && title_w >= 82.0 {
                (join_prefix_str("STAGE ", output), self.theme.text_primary)
            } else if !output.is_empty() && title_w >= 46.0 {
                (output.clone(), self.theme.text_primary)
            } else {
                ("STAGE".to_owned(), self.theme.text_primary)
            }
        } else if !output.is_empty() && title_w >= 90.0 {
            (
                join_prefix_str(":: STAGE ", output),
                self.theme.text_primary,
            )
        } else {
            (":: STAGE".to_owned(), self.theme.text_primary)
        };
        let style = TextStyle {
            px: self.small_px,
            color,
            z: 0.2,
        };
        self.text_in(title, r[0] + 6.0, r, title_w, style);
    }

    /// Calm borderless 2-tab segmented strip (`Workspace` | `Apps`) right below the header.
    pub fn tab_bar(&mut self) {
        let h = 24.0;
        if self.y + h > self.max_y || self.w < 40.0 {
            return;
        }
        let t = self.theme;
        let Some(track) = self.boxed(
            [self.x, self.y, self.w, h],
            BoxStyle::flat(t.bg_panel.with_alpha(0.45), t.radius_sm, 0.08),
        ) else {
            return;
        };

        let pad = 2.0;
        let gap = 3.0;
        let inner_w = (track[2] - pad * 2.0 - gap).max(0.0);
        let seg_w = inner_w * 0.5;
        let seg_h = (track[3] - pad * 2.0).max(8.0);
        let seg_y = track[1] + pad;
        let compact = seg_w < 72.0;

        let ws_label = if compact { "Work" } else { "Workspace" };
        let apps_label_owned = (self.model.live_summary.total_count > 0)
            .then(|| join_prefix_u64("Apps ", self.model.live_summary.total_count as u64));
        let apps_label = apps_label_owned.as_deref().unwrap_or("Apps");

        let tabs = [
            (
                track[0] + pad,
                "dock:tab:workspace",
                ws_label,
                self.model.active_tab == DockTab::Workspace,
            ),
            (
                track[0] + pad + seg_w + gap,
                "dock:tab:apps",
                apps_label,
                self.model.active_tab == DockTab::Apps,
            ),
        ];

        for (x, id, label, active) in tabs {
            let look = if active {
                (
                    Ink {
                        fill: t.bg_selected,
                        border: Color([0.0; 4]),
                        text: t.text_primary,
                    },
                    0.0,
                )
            } else {
                (
                    Ink {
                        fill: Color([0.0; 4]),
                        border: Color([0.0; 4]),
                        text: t.text_muted,
                    },
                    0.0,
                )
            };
            if let Some(r) = self.pill(
                [x, seg_y, seg_w, seg_h],
                id,
                (label, self.caption_px),
                (4.0, 4.0),
                look,
            ) {
                if active && r[2] > 12.0 {
                    let bar_w = (r[2] - 16.0).max(8.0).min(r[2] - 4.0);
                    let bar_x = r[0] + (r[2] - bar_w) * 0.5;
                    self.boxed(
                        [bar_x, r[1] + r[3] - 2.0, bar_w, 2.0],
                        BoxStyle::flat(t.accent, 1.0, 0.16),
                    );
                }
            }
        }

        self.y += h + SECTION_GAP;
    }

    /// A shader, plugin or config error, or an active probe.
    pub fn notice(&mut self) {
        let Some((label, color)) = &self.model.notice else {
            return;
        };
        let label = label.trim();
        if label.is_empty() || self.y + BAR_H > self.max_y || self.w < 24.0 {
            return;
        }
        let color = Color(clean_color(*color));
        let style = BoxStyle {
            fill: color.with_alpha(0.18),
            border: color.with_alpha(0.65),
            border_width: 1.0,
            radius: self.theme.radius_sm,
            z: 0.1,
        };
        let text_style = TextStyle {
            px: self.small_px,
            color: self.theme.text_primary,
            z: 0.2,
        };
        self.bar(self.y, style, label, text_style);
        self.y += BAR_H + SECTION_GAP;
    }

    /// A pill per workspace, wrapped into as many rows as fit.
    pub fn workspaces(&mut self) {
        if self.y + self.caption_h > self.max_y || self.w < 24.0 {
            return;
        }
        let win_meta = join_u64_suffix(self.model.window_count as u64, " win");
        self.heading("WORKSPACES", &win_meta);
        self.y += self.caption_h + 3.0;

        let mut x = self.x;
        let mut row_started = false;
        for (id, name, active, urgent) in &self.model.workspaces {
            let w = (approx_text_width(name, self.small_px) + 14.0)
                .clamp(28.0, self.w.max(28.0))
                .min(self.w);
            if row_started && x + w > self.x + self.w + 0.5 {
                x = self.x;
                self.y += BAR_H + PILL_GAP;
                row_started = false;
            }
            if self.y + BAR_H > self.max_y {
                break;
            }
            let look = if *urgent {
                let ink = Ink {
                    fill: self.theme.border_urgent.with_alpha(0.22),
                    border: self.theme.border_urgent.with_alpha(0.85),
                    text: self.theme.text_primary,
                };
                (ink, 1.0)
            } else {
                self.selectable(*active)
            };
            let rect = [x, self.y, w, BAR_H];
            let label = (name.as_str(), self.small_px);
            self.pill(rect, join_prefix_u64("ws:", *id), label, (4.0, 4.0), look);
            x += w + PILL_GAP;
            row_started = true;
        }
        self.y += if row_started {
            BAR_H + SECTION_GAP
        } else {
            2.0
        };
    }

    /// One sleek 24px utility row directly under `WORKSPACES`:
    /// - `fleet_enabled`: `+ New` (`dock:spawn_agent`) · `Cmd` · `Settings`
    /// - `!fleet_enabled`: `+ Term` (`dock:spawn_terminal`) · `Cmd` · `Settings`
    pub fn controls(&mut self) {
        if self.y + CONTROL_H > self.max_y || self.w < 40.0 {
            return;
        }
        let model = self.model;
        let caption_px = self.caption_px;
        let thirds = self.thirds();
        let narrow = thirds[0].1 < 52.0;

        let primary_look = (
            Ink {
                fill: self.theme.accent.with_alpha(0.16),
                border: Color([0.0; 4]),
                text: self.theme.accent.with_alpha(0.96),
            },
            0.0,
        );
        let (primary_id, primary_label) = match (model.fleet_enabled, narrow) {
            (true, false) => ("dock:spawn_agent", "+ New"),
            (true, true) => ("dock:spawn_agent", "+New"),
            (false, false) => ("dock:spawn_terminal", "+ Term"),
            (false, true) => ("dock:spawn_terminal", "+Term"),
        };
        self.pill(
            [thirds[0].0, self.y, thirds[0].1, CONTROL_H],
            primary_id,
            (primary_label, caption_px),
            (4.0, 4.0),
            primary_look,
        );

        let quiet_look = self.selectable(false);
        self.pill(
            [thirds[1].0, self.y, thirds[1].1, CONTROL_H],
            "dock:toggle_palette",
            ("Cmd", caption_px),
            (4.0, 4.0),
            quiet_look,
        );

        let settings_label = if narrow { "Cfg" } else { "Settings" };
        self.button(
            [thirds[2].0, self.y, thirds[2].1, CONTROL_H],
            "dock:toggle_settings",
            settings_label,
            model.settings_open,
            caption_px,
        );

        self.y += CONTROL_H + SECTION_GAP;
    }

    /// `(x, width)` of three equal columns. The last ends exactly at the column's edge.
    fn thirds(&self) -> [(f32, f32); 3] {
        let w = ((self.w - BUTTON_GAP * 2.0) / 3.0).max(0.0);
        let last = (w + BUTTON_GAP) * 2.0;
        [
            (self.x, w),
            (self.x + w + BUTTON_GAP, w),
            (self.x + last, (self.w - last).max(0.0)),
        ]
    }

    /// The focused window's title, or how many windows are open.
    pub fn footer(&mut self) {
        let Some(y) = self.footer_y.filter(|_| self.w >= 24.0) else {
            return;
        };
        let style = BoxStyle::flat(
            self.theme.bg_panel.with_alpha(0.50),
            self.theme.radius_sm,
            0.08,
        );
        let focused = self.model.focused_title.trim();
        let text_style = self.caption_style();
        if focused.is_empty() {
            let text = join_u64_suffix(self.model.window_count as u64, " open");
            self.bar(y, style, text, text_style);
        } else {
            self.bar(y, style, focused, text_style);
        }
    }

    /// The line and the drag target on the edge that faces the windows. Painted last, so it
    /// wins over whatever it overlaps.
    pub fn resize_edge(&mut self) {
        let (w, h) = self.bounds;
        let line_w = if self.model.resizing {
            2.0_f32
        } else {
            1.0_f32
        }
        .min(w);
        let (edge_x, line_x) = match self.model.side {
            DockSide::Left => (w - self.resize_w, (w - line_w).max(0.0)),
            DockSide::Right => (0.0, 0.0),
        };
        let fill = if self.model.resizing {
            self.theme.accent
        } else {
            self.theme.border_subtle.with_alpha(0.55)
        };
        self.boxed([line_x, 0.0, line_w, h], BoxStyle::flat(fill, 0.0, 0.3));
        if let Some(r) = clip_to_bounds([edge_x, 0.0, self.resize_w, h], self.bounds) {
            self.hit("dock:resize_edge", r);
        }
    }
}
