//! The dock's fixed sections: header, notice, workspaces, controls, footer and resize edge.

use super::painter::{BoxStyle, Ink, Painter, TextStyle, BAR_H, SECTION_GAP};
use super::{DockSide, DockTab};
use crate::draw::{approx_text_width, clean_color, clip_to_bounds};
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
        if let Some(r) = self.boxed([self.x, self.y, self.w, h], style) {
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
        let (title, color) = if self.model.moving {
            ("MOVE L / R".to_owned(), self.theme.accent)
        } else if !output.is_empty() && title_w >= 90.0 {
            (format!(":: STAGE {output}"), self.theme.text_primary)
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
        let apps_label = if self.model.live_summary.total_count > 0 {
            format!("Apps {}", self.model.live_summary.total_count)
        } else {
            "Apps".to_owned()
        };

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
                apps_label.as_str(),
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
        self.heading("WORKSPACES", &format!("{} win", self.model.window_count));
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
            self.pill(rect, format!("ws:{id}"), label, (4.0, 4.0), look);
            x += w + PILL_GAP;
            row_started = true;
        }
        self.y += if row_started {
            BAR_H + SECTION_GAP
        } else {
            2.0
        };
    }

    /// Camera, panel and launch buttons, a row each.
    pub fn controls(&mut self) {
        if self.y + self.caption_h + CONTROL_H > self.max_y || self.w < 40.0 {
            return;
        }
        self.text("CONTROLS", [self.x, self.y], self.w, self.caption_style());
        self.y += self.caption_h + 3.0;

        let model = self.model;
        let (caption_px, small_px) = (self.caption_px, self.small_px);
        let thirds = self.thirds();

        let compact = thirds[0].1 < 64.0;
        let (projection, is_3d) = projection_label(&model.projection_label, compact);
        let (overview, fit_all) = if compact {
            ("View", "Fit")
        } else {
            ("Overview", "Fit All")
        };
        let fit = model.fit_all_overview;
        let camera = [
            ("toggle_projection", projection, is_3d),
            ("toggle_overview", overview, model.overview && !fit),
            ("dock:toggle_fit_all", fit_all, model.overview && fit),
        ];
        self.button_row(thirds, camera, CONTROL_H, caption_px, BUTTON_GAP);

        let map = if model.minimap_visible {
            "Minimap"
        } else {
            "Map Off"
        };
        let panels = [
            ("dock:toggle_minimap", map, model.minimap_visible),
            ("dock:toggle_settings", "Settings", model.settings_open),
        ];
        self.button_row(self.halves(), panels, CONTROL_H, small_px, BUTTON_GAP);

        if self.y + BAR_H <= self.max_y {
            let quiet = (
                Ink {
                    fill: self.theme.bg_panel.with_alpha(0.75),
                    border: Color([0.0; 4]),
                    text: self.theme.text_muted,
                },
                0.0,
            );
            if model.fleet_enabled {
                let quarters = self.quarters();
                let compact_launch = quarters[0].1 < 48.0;
                let accent_pill = (
                    Ink {
                        fill: self.theme.accent.with_alpha(0.14),
                        border: Color([0.0; 4]),
                        text: self.theme.accent.with_alpha(0.95),
                    },
                    0.0,
                );
                let launch = if compact_launch {
                    [
                        ("dock:spawn_terminal", "+T", quiet),
                        ("dock:spawn_agent", "+A", accent_pill),
                        ("dock:spawn_repo", "+R", quiet),
                        ("dock:toggle_palette", "Cmd", quiet),
                    ]
                } else {
                    [
                        ("dock:spawn_terminal", "+Term", quiet),
                        ("dock:spawn_agent", "+Agent", accent_pill),
                        ("dock:spawn_repo", "+Repo", quiet),
                        ("dock:toggle_palette", "Cmd", quiet),
                    ]
                };
                for ((x, w), (id, label, look)) in quarters.into_iter().zip(launch) {
                    self.pill(
                        [x, self.y, w, BAR_H],
                        id,
                        (label, caption_px),
                        (4.0, 4.0),
                        look,
                    );
                }
            } else {
                let launch = [
                    ("dock:spawn_terminal", "+Term"),
                    ("dock:spawn_repo", "+Repo"),
                    ("dock:toggle_palette", "Cmd"),
                ];
                for ((x, w), (id, label)) in thirds.into_iter().zip(launch) {
                    self.pill(
                        [x, self.y, w, BAR_H],
                        id,
                        (label, caption_px),
                        (5.0, 5.0),
                        quiet,
                    );
                }
            }
            self.y += BAR_H + SECTION_GAP;
        }
    }

    /// A row of `(id, label, active)` buttons in `columns`, when there is room for it.
    fn button_row<const N: usize>(
        &mut self,
        columns: [(f32, f32); N],
        buttons: [(&str, &str, bool); N],
        h: f32,
        px: f32,
        gap_below: f32,
    ) {
        if self.y + h > self.max_y {
            return;
        }
        for ((x, w), (id, label, active)) in columns.into_iter().zip(buttons) {
            self.button([x, self.y, w, h], id, label, active, px);
        }
        self.y += h + gap_below;
    }

    /// `(x, width)` of two equal columns.
    fn halves(&self) -> [(f32, f32); 2] {
        let w = ((self.w - BUTTON_GAP) * 0.5).max(0.0);
        [(self.x, w), (self.x + w + BUTTON_GAP, w)]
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

    /// `(x, width)` of four equal columns. The last ends exactly at the column's edge.
    fn quarters(&self) -> [(f32, f32); 4] {
        let w = ((self.w - PILL_GAP * 3.0) / 4.0).max(0.0);
        let last = (w + PILL_GAP) * 3.0;
        [
            (self.x, w),
            (self.x + w + PILL_GAP, w),
            (self.x + (w + PILL_GAP) * 2.0, w),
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
        let text = if focused.is_empty() {
            format!("{} open", self.model.window_count)
        } else {
            focused.to_owned()
        };
        self.bar(y, style, &text, self.caption_style());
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

/// The projection button's label, and whether the projection is a 3D one.
fn projection_label(raw: &str, compact: bool) -> (&str, bool) {
    let full = match raw.trim() {
        "" => "Ortho 2D",
        label => label,
    };
    let lower = full.to_ascii_lowercase();
    let is_3d = lower.contains("3d") || lower.contains("persp");
    let label = match (compact, is_3d) {
        (false, _) => full,
        (true, true) => "3D",
        (true, false) => "2D",
    };
    (label, is_3d)
}
