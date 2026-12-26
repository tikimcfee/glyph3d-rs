//! The dock sidebar's `Apps` tab: resident live-program summary, scrollable process list, and
//! boot-error shelf, rendered in Stage's calm, borderless `ui-soft` aesthetic.

use super::painter::{BoxStyle, Ink, Painter, TextStyle, SECTION_GAP};
use super::{DockListScrollBounds, DockLiveAppEntry, DockViewportBounds};
use crate::draw::{clip_to_bounds, join_prefix_str};
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::theme::Color;

/// Height of one resident-app row (name + inline actions on top, status/hooks/fuel below).
const APP_ROW_H: f32 = 48.0;
const APP_ROW_GAP: f32 = 5.0;
const APP_LIST_PAD_Y: f32 = 2.0;
const BOOT_ERR_ROW_H: f32 = 20.0;
const BOOT_ERR_GAP: f32 = 3.0;
const MAX_VISIBLE_BOOT_ERRORS: usize = 3;

/// Calm semantic status colours for the slim 2 px left bar and status label.
const COLOR_RUNNING: Color = Color([0.22, 0.82, 0.56, 1.0]);
const COLOR_PAUSED: Color = Color([0.95, 0.68, 0.18, 1.0]);
const COLOR_FAULTED: Color = Color([0.96, 0.36, 0.32, 1.0]);

impl Painter<'_> {
    /// Paint the `Apps` tab contents: summary strip, GPU-clipped scrollable resident-app list
    /// (`dock:app_list`), slim scrollbar, and optional boot-error shelf at the bottom.
    pub fn apps_view(&mut self) -> DockListScrollBounds {
        if self.y + self.caption_h + 18.0 > self.max_y || self.w < 40.0 {
            return DockListScrollBounds::default();
        }

        // Compact runtime summary strip above the scrollable list.
        self.apps_summary();

        if self.y + self.caption_h + 16.0 > self.max_y {
            return DockListScrollBounds::default();
        }

        // Reserve bottom space for boot errors only when present and the dock is tall enough.
        let boot_err_count = self
            .model
            .live_summary
            .boot_errors
            .len()
            .min(MAX_VISIBLE_BOOT_ERRORS);
        let boot_err_h = if boot_err_count > 0 {
            let needed = SECTION_GAP
                + self.caption_h
                + 3.0
                + boot_err_count as f32 * (BOOT_ERR_ROW_H + BOOT_ERR_GAP);
            if self.max_y - self.y > needed + 72.0 {
                needed
            } else {
                0.0
            }
        } else {
            0.0
        };

        let list_bottom = (self.max_y - boot_err_h).max(self.y);
        let total = self.model.live_apps.len();
        let body_y = self.y + self.caption_h + 4.0;
        let list_h = (list_bottom - body_y).max(0.0);

        self.heading("RESIDENT APPS", &total.to_string());
        self.y = body_y;

        let content_height = if total == 0 {
            0.0
        } else {
            total as f32 * APP_ROW_H
                + (total.saturating_sub(1)) as f32 * APP_ROW_GAP
                + APP_LIST_PAD_Y * 2.0
        };
        let mut viewport_height = 0.0;

        if list_h >= 12.0 {
            if let Some(vp) = clip_to_bounds([self.x, self.y, self.w, list_h], self.bounds) {
                viewport_height = vp[3];
                self.hit("dock:app_list", vp);
                if self.model.live_apps.is_empty() {
                    self.apps_empty_state(vp);
                } else {
                    let max_scroll = (content_height - vp[3]).max(0.0);
                    let scroll = if self.model.live_app_scroll_px.is_finite() {
                        self.model.live_app_scroll_px.clamp(0.0, max_scroll)
                    } else {
                        0.0
                    };
                    let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 48.0;
                    let row_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);
                    let pitch = APP_ROW_H + APP_ROW_GAP;
                    let first = (((scroll - APP_LIST_PAD_Y - 2.0) / pitch).floor().max(0.0)
                        as usize)
                        .min(total);
                    let end = (((scroll + vp[3] - APP_LIST_PAD_Y + 2.0) / pitch)
                        .ceil()
                        .max(0.0) as usize)
                        .min(total)
                        .max(first);
                    self.begin_clip(vp, end.saturating_sub(first));
                    for idx in first..end {
                        let ry = vp[1] + APP_LIST_PAD_Y + idx as f32 * pitch - scroll;
                        self.app_row([vp[0], ry, row_w, APP_ROW_H], &self.model.live_apps[idx]);
                    }
                    self.end_clip();
                    if has_sb {
                        let _ = self.canvas.paint_scrollbar(
                            vp,
                            content_height,
                            scroll,
                            self.theme,
                            0.28,
                        );
                    }
                }
            }
        }
        self.y = list_bottom;

        if boot_err_h > 0.0 {
            self.apps_boot_errors(boot_err_count);
        }

        DockListScrollBounds {
            open_surfaces: DockViewportBounds::default(),
            hidden_terminals: DockViewportBounds::default(),
            live_apps: DockViewportBounds {
                content_height,
                viewport_height,
            },
        }
    }

    /// Calm borderless summary card showing runtime state, running count, and exclusive owners.
    fn apps_summary(&mut self) {
        let summary = &self.model.live_summary;
        let show_owners = summary.live_runtime
            && (summary.total_count > 0
                || summary.arrange_owner.is_some()
                || summary.world_owner.is_some());
        let line_h = self.caption_h + 2.0;
        let box_h = if show_owners {
            8.0 + line_h * 2.0
        } else {
            8.0 + line_h
        };
        if self.y + box_h > self.max_y {
            return;
        }
        let Some(r) = self.boxed(
            [self.x, self.y, self.w, box_h],
            BoxStyle::flat(
                self.theme.bg_panel.with_alpha(0.45),
                self.theme.radius_sm,
                0.08,
            ),
        ) else {
            return;
        };

        let inner_w = (r[2] - 14.0).max(0.0);
        let text_x = r[0] + 7.0;
        let line1_rect = [r[0], r[1] + 4.0, r[2], line_h];
        if !summary.live_runtime {
            self.text_in(
                "Run cargo glyph live for live apps",
                text_x,
                line1_rect,
                inner_w,
                TextStyle {
                    px: self.caption_px,
                    color: self.theme.text_muted,
                    z: 0.2,
                },
            );
        } else {
            let count_text = if summary.total_count == 0 {
                "0 running".to_owned()
            } else {
                format!("{}/{} running", summary.running_count, summary.total_count)
            };
            let count_color = if summary.running_count > 0 {
                self.theme.text_primary
            } else {
                self.theme.text_muted
            };
            self.text_in(
                count_text,
                text_x,
                line1_rect,
                inner_w,
                TextStyle {
                    px: self.small_px,
                    color: count_color,
                    z: 0.2,
                },
            );
            if show_owners {
                let compact = r[2] < 205.0;
                let arr = summary.arrange_owner.as_deref().unwrap_or("none");
                let wld = summary.world_owner.as_deref().unwrap_or("none");
                let owners = if compact {
                    format!("Arr: {arr} · Wld: {wld}")
                } else {
                    format!("Arrange: {arr} · World: {wld}")
                };
                let line2_rect = [r[0], r[1] + 4.0 + line_h, r[2], line_h];
                self.text_in(owners, text_x, line2_rect, inner_w, self.caption_style());
            }
        }

        self.y += box_h + SECTION_GAP * 0.75;
        if self.y + 4.0 < self.max_y {
            self.divider();
            self.y += SECTION_GAP * 0.75;
        }
    }

    /// Quiet empty-state guidance inside the scrollable list region.
    fn apps_empty_state(&mut self, list_rect: [f32; 4]) {
        if list_rect[2] < 32.0 || list_rect[3] < 24.0 {
            return;
        }
        let max_w = (list_rect[2] - 12.0).max(0.0);
        let x = list_rect[0] + 6.0;
        let y = list_rect[1] + 8.0;
        let (title, hint) = if self.model.live_summary.live_runtime {
            ("No resident apps loaded", "Load via stagectl live load")
        } else {
            (
                "Live runtime inactive",
                "Run cargo glyph live for live apps",
            )
        };
        self.text(
            title,
            [x, y],
            max_w,
            TextStyle {
                px: self.small_px,
                color: self.theme.text_muted,
                z: 0.2,
            },
        );
        let hint_y = y + self.small_px + 6.0;
        if hint_y + self.caption_px <= list_rect[1] + list_rect[3] {
            self.text(
                hint,
                [x, hint_y],
                max_w,
                TextStyle {
                    px: self.caption_px,
                    color: self.theme.text_muted.with_alpha(0.75),
                    z: 0.2,
                },
            );
        }
    }

    /// One calm, borderless resident-app card row.
    fn app_row(&mut self, rect: [f32; 4], entry: &DockLiveAppEntry) {
        let t = self.theme;
        let (status_label, status_color, row_fill) = if entry.faulted {
            // A tint, as an urgent row's: the HUD blends in linear light, where 4% of a bright
            // colour already reads, and more drowns the row's own `Err` chip.
            ("FAULTED", COLOR_FAULTED, COLOR_FAULTED.with_alpha(0.04))
        } else if entry.enabled {
            ("RUNNING", COLOR_RUNNING, t.bg_panel.with_alpha(0.56))
        } else {
            ("PAUSED", COLOR_PAUSED, t.bg_panel.with_alpha(0.28))
        };

        let Some(r) = self.boxed(rect, BoxStyle::flat(row_fill, t.radius_sm, 0.10)) else {
            return;
        };
        // Row body hit box (pushed first so right-aligned Keep and Unload buttons win hit_test).
        // Clicking the row body OR the visual On/Off pill toggles enabled state cleanly.
        self.hit(join_prefix_str("dock:app:toggle:", &entry.name), r);

        // Slim 2 px left status bar.
        if r[2] > 10.0 {
            self.side_bar(r, (2.0, 5.0), status_color);
        }

        let left = r[0] + 9.0;
        let mut right = r[0] + r[2] - 5.0;
        let top_rect = [r[0], r[1] + 5.0, r[2], 18.0];
        let bot_rect = [r[0], r[1] + 25.0, r[2], 17.0];

        // Top-right inline action buttons (pushed after the row hit box for top hit precedence).
        let narrow = r[2] < 176.0;
        let btn_h = 18.0_f32.min((r[3] - 10.0).max(12.0));
        let btn_y = top_rect[1];

        // 1. Unload (`×`) button on far right.
        let unload_w = 18.0;
        if right - unload_w > left + 24.0 {
            let x = right - unload_w;
            let ink = Ink {
                fill: t.bg_raised.with_alpha(0.32),
                border: Color([0.0; 4]),
                text: t.text_muted.with_alpha(0.85),
            };
            self.pill(
                [x, btn_y, unload_w, btn_h],
                join_prefix_str("dock:app:unload:", &entry.name),
                ("×", self.small_px),
                (2.0, 2.0),
                (ink, 0.0),
            );
            right = x - 3.0;
        }

        // 2. Keep / Drop toggle pill (`Kept` / `Kept*` / `Keep`).
        let keep_label = if narrow {
            if entry.kept {
                "K"
            } else {
                "+"
            }
        } else if entry.kept && entry.kept_current {
            "Kept"
        } else if entry.kept {
            "Kept*"
        } else {
            "Keep"
        };
        let keep_w = (self.theme.text_width(keep_label, self.caption_px) + 10.0).max(20.0);
        if right - keep_w > left + 28.0 {
            let x = right - keep_w;
            let ink = if entry.kept && entry.kept_current {
                Ink {
                    fill: t.accent.with_alpha(0.20),
                    border: Color([0.0; 4]),
                    text: t.accent,
                }
            } else if entry.kept {
                Ink {
                    fill: COLOR_PAUSED.with_alpha(0.20),
                    border: Color([0.0; 4]),
                    text: COLOR_PAUSED,
                }
            } else {
                Ink {
                    fill: t.bg_raised.with_alpha(0.42),
                    border: Color([0.0; 4]),
                    text: t.text_muted,
                }
            };
            self.pill(
                [x, btn_y, keep_w, btn_h],
                join_prefix_str("dock:app:keep:", &entry.name),
                (keep_label, self.caption_px),
                (4.0, 4.0),
                (ink, 0.0),
            );
            right = x - 3.0;
        }

        // 3. Visual Pause/Play (`On` / `Off` / `Err`) chip — clicks fall through cleanly to the
        // row's `dock:app:toggle:<name>` hit box without creating a duplicate hit ID.
        let toggle_label = if entry.faulted {
            "Err"
        } else if entry.enabled {
            "On"
        } else {
            "Off"
        };
        let toggle_w = (self.theme.text_width(toggle_label, self.caption_px) + 10.0).max(22.0);
        if right - toggle_w > left + 28.0 {
            let x = right - toggle_w;
            let chip_rect = [x, btn_y, toggle_w, btn_h];
            if let Some(cr) = self.boxed(
                chip_rect,
                BoxStyle::flat(status_color.with_alpha(0.20), t.radius_sm, 0.14),
            ) {
                let inner_w = (cr[2] - 4.0).max(0.0);
                let spare =
                    (inner_w - self.theme.text_width(toggle_label, self.caption_px)).max(0.0);
                self.text_in(
                    toggle_label,
                    cr[0] + 2.0 + spare * 0.5,
                    cr,
                    inner_w,
                    TextStyle {
                        px: self.caption_px,
                        color: status_color,
                        z: 0.22,
                    },
                );
            }
            right = x - 4.0;
        }

        // Top-left app name.
        let name_w = (right - left).max(0.0);
        if name_w > 6.0 {
            let name_color = if entry.enabled || entry.faulted {
                t.text_primary
            } else {
                t.text_muted
            };
            self.text_in(
                &entry.name,
                left,
                top_rect,
                name_w,
                TextStyle {
                    px: self.small_px,
                    color: name_color,
                    z: 0.22,
                },
            );
        }

        // Bottom line: status label + owner/hooks/fuel (or fault error snippet).
        let bot_w = (r[0] + r[2] - 6.0 - left).max(0.0);
        if bot_w > 12.0 {
            let status_w = self.theme.text_width(status_label, self.caption_px);
            self.text_in(
                status_label,
                left,
                bot_rect,
                status_w.min(bot_w) + 1.0,
                TextStyle {
                    px: self.caption_px,
                    color: status_color,
                    z: 0.22,
                },
            );

            let rest_x = left + status_w + 5.0;
            let rest_w = (r[0] + r[2] - 6.0 - rest_x).max(0.0);
            if rest_w > 14.0 {
                let detail = format_app_metadata(entry);
                if !detail.is_empty() {
                    let detail_color = if entry.faulted && entry.last_error.is_some() {
                        COLOR_FAULTED.with_alpha(0.88)
                    } else {
                        t.text_muted.with_alpha(0.85)
                    };
                    self.text_in(
                        detail,
                        rest_x,
                        bot_rect,
                        rest_w,
                        TextStyle {
                            px: self.caption_px,
                            color: detail_color,
                            z: 0.22,
                        },
                    );
                }
            }
        }
    }

    /// Subtle boot-errors shelf at the bottom of the `Apps` tab.
    fn apps_boot_errors(&mut self, max_rows: usize) {
        self.y += SECTION_GAP * 0.5;
        let total = self.model.live_summary.boot_errors.len();
        self.heading("BOOT ERRORS", &total.to_string());
        self.y += self.caption_h + 3.0;

        for (name, err) in self.model.live_summary.boot_errors.iter().take(max_rows) {
            if self.y + BOOT_ERR_ROW_H > self.max_y + 0.5 {
                break;
            }
            if let Some(r) = self.boxed(
                [self.x, self.y, self.w, BOOT_ERR_ROW_H],
                BoxStyle::flat(COLOR_FAULTED.with_alpha(0.04), self.theme.radius_sm, 0.10),
            ) {
                self.side_bar(r, (2.0, 3.0), COLOR_FAULTED);
                let first = err.lines().next().unwrap_or("").trim();
                let label = if first.is_empty() {
                    name.clone()
                } else {
                    format!("{name}: {first}")
                };
                let max_w = (r[2] - 12.0).max(0.0);
                if max_w > 6.0 {
                    self.text_in(
                        label,
                        r[0] + 8.0,
                        r,
                        max_w,
                        TextStyle {
                            px: self.caption_px,
                            color: COLOR_FAULTED,
                            z: 0.22,
                        },
                    );
                }
            }
            self.y += BOOT_ERR_ROW_H + BOOT_ERR_GAP;
        }
    }
}

/// Compact metadata string for the second line of an app row: owner badge, hooks, fuel, or error.
fn format_app_metadata(entry: &DockLiveAppEntry) -> String {
    if entry.faulted {
        if let Some(err) = entry.last_error.as_deref() {
            let first = err.lines().next().unwrap_or("").trim();
            if !first.is_empty() {
                return format!("· {first}");
            }
        }
    }
    let mut parts: Vec<String> = Vec::with_capacity(3);
    match (entry.arrange_owner, entry.world_owner) {
        (true, true) => parts.push("[ARR·WLD]".to_owned()),
        (true, false) => parts.push("[ARR]".to_owned()),
        (false, true) => parts.push("[WLD]".to_owned()),
        (false, false) => {}
    }
    if !entry.hooks.is_empty() {
        let hooks: Vec<String> = entry
            .hooks
            .iter()
            .map(|h| {
                if entry.muted_hooks.iter().any(|m| m == h) {
                    format!("~{h}")
                } else {
                    h.clone()
                }
            })
            .collect();
        parts.push(hooks.join(", "));
    }
    if entry.fuel > 0 {
        parts.push(format_fuel(entry.fuel));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("· {}", parts.join(" · "))
    }
}

/// Format instruction fuel concisely (`420f`, `20k`, `1.2M`).
fn format_fuel(fuel: u64) -> String {
    if fuel >= 1_000_000 {
        format!("{:.1}M", fuel as f64 / 1_000_000.0)
    } else if fuel >= 1_000 {
        let k = (fuel + 500) / 1_000;
        format!("{k}k")
    } else {
        format!("{fuel}f")
    }
}
