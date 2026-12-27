//! The dock's two scrolling lists: the other windows, and the groups with their terminals.

use super::painter::{BoxStyle, Ink, Painter, TextStyle, SECTION_GAP};
use super::{
    DockAgentState, DockHiddenTerminalEntry, DockListScrollBounds, DockSurfaceEntry,
    DockViewportBounds,
};
use crate::display_width::display_width;
use crate::draw::{
    clean_color, clip_to_bounds, decimal_digits, join_prefix_str, join_prefix_u64, join_u64_suffix,
};
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::theme::Color;

pub(super) const LIST_PAD_Y: f32 = 2.0;
const ROW_GAP: f32 = 3.0;
/// How far a row is indented for each level it is under: a group under its machine, a
/// terminal under its group. One step is a fold chevron's column, so a row starts where the
/// name of the row above it starts.
pub(super) const DEPTH_STEP: f32 = 12.0;
const WINDOW_ROW_H: f32 = 28.0;
const GROUP_ROW_H: f32 = 24.0;
const GROUPS_HEADER_H: f32 = 20.0;

/// Soft emerald dot for online machine section headers.
const ONLINE_DOT: Color = Color([0.30, 0.80, 0.56, 0.92]);

/// How much of the urgent colour an urgent row is tinted with: enough to find the row, little
/// enough that its status pill and its title keep their own colours. Its rail says the rest.
/// The HUD blends in linear light, where 4% of a bright colour over a dark panel is already a
/// plain tint (9% reads as a fill).
pub(super) const URGENT_TINT: f32 = 0.04;

/// How many columns a window's kind badge holds.
const KIND_BADGE_COLS: usize = 4;

/// The widest a status pill gets when it names its agent (`cedar: IDLE`).
const NAMED_PILL_MAX_W: f32 = 96.0;

/// The status of a pill's label: what follows its `name: `, when it has one.
pub(super) fn status_word(label: &str) -> &str {
    label
        .rsplit_once(": ")
        .map_or(label, |(_, status)| status)
        .trim()
}

/// Border of anything that ends a terminal, and the bars of a row whose kill is armed.
pub(super) const HAZARD: Color = Color([0.98, 0.48, 0.14, 1.0]);
pub(super) const HAZARD_BAR: Color = Color([1.0, 0.72, 0.12, 1.0]);

/// A row being filled from both ends: what is left between `left` and `right` is the title's.
pub(super) struct Row {
    pub rect: [f32; 4],
    pub left: f32,
    pub right: f32,
    pub tag_h: f32,
}

/// The button at the right end of a row that closes, kills or stops it.
struct EndButton {
    id: String,
    label: &'static str,
    max_px: f32,
    wide: bool,
    ink: Ink,
    border_width: f32,
}

/// Total pixel content height of a list containing `count` rows of height `row_h`.
fn box_height(count: usize, row_h: f32) -> f32 {
    if count == 0 {
        return 0.0;
    }
    let count = count as f32;
    count * row_h + (count - 1.0).max(0.0) * ROW_GAP + LIST_PAD_Y * 2.0
}

pub(super) fn clean_scroll_offset(raw: f32, max_scroll: f32) -> f32 {
    if raw.is_finite() {
        raw.clamp(0.0, max_scroll.max(0.0))
    } else {
        0.0
    }
}

/// O(1) visible index range `[first, end)` for uniform-pitch rows inside a clipped viewport.
fn visible_index_range(total: usize, scroll: f32, vp_h: f32, row_h: f32) -> (usize, usize) {
    if total == 0 || vp_h <= 0.0 {
        return (0, 0);
    }
    let pitch = row_h + ROW_GAP;
    let first = (((scroll - LIST_PAD_Y - 2.0) / pitch).floor().max(0.0) as usize).min(total);
    let end = (((scroll + vp_h - LIST_PAD_Y + 2.0) / pitch).ceil().max(0.0) as usize).min(total);
    (first, end.max(first))
}

/// `path` in at most `max_cols` display columns: whole, or its last folders behind a `…`.
/// Returns `(shortened, display_cols)` so the caller does not re-measure a non-ASCII `"…"` prefix.
/// `None` when not even the last folder fits.
pub(super) fn shorten_path(path: &str, max_cols: usize) -> Option<(String, usize)> {
    if path.is_empty() || max_cols == 0 {
        return None;
    }
    let full_cols = display_width(path);
    if full_cols <= max_cols {
        return Some((path.to_owned(), full_cols));
    }
    if max_cols <= 1 {
        return None;
    }
    let tail_budget = max_cols - 1;
    for (at, _) in path.match_indices('/') {
        let tail = &path[at..];
        let tail_cols = display_width(tail);
        if tail_cols <= tail_budget {
            let mut out = String::with_capacity('…'.len_utf8() + tail.len());
            out.push('…');
            out.push_str(tail);
            return Some((out, 1 + tail_cols));
        }
    }
    None
}

/// How much of a kill's confirm time is left, `0.0` when it isn't armed.
pub(super) fn armed_progress(progress: f32) -> f32 {
    if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// True when a group header (`group: Some(_)`) represents a group with hidden terminals tucked
/// away and zero open panes currently shown under it, so it gets calm dimmed styling.
pub(super) fn is_hidden_only_group(
    entries: &[DockHiddenTerminalEntry],
    idx: usize,
    entry: &DockHiddenTerminalEntry,
) -> bool {
    if entry.group.is_none() || entry.hidden_count == 0 {
        return false;
    }
    let has_open_child = entries[idx + 1..]
        .iter()
        .take_while(|e| e.group.is_none() && e.machine.is_none())
        .any(|e| e.open);
    if has_open_child {
        return false;
    }
    let sub = entry.subtitle.trim();
    sub.is_empty()
        || sub
            .strip_suffix(" hidden")
            .and_then(|n| n.parse::<usize>().ok())
            == Some(entry.hidden_count)
}

impl Painter<'_> {
    /// Both lists in what is left above the footer.
    ///
    /// Auto-hides `OTHER WINDOWS` completely when `model.surfaces` is empty so `GROUPS` reclaims
    /// the full vertical height.
    pub fn lists(&mut self) -> DockListScrollBounds {
        if self.model.surfaces.is_empty() && self.model.hidden_terminals.is_empty() {
            return DockListScrollBounds::default();
        }
        if self.y + 1.0 < self.max_y && self.w >= 16.0 {
            self.divider();
            self.y += 1.0 + SECTION_GAP;
        }
        if self.y + self.caption_h + 16.0 > self.max_y || self.w < 24.0 {
            return DockListScrollBounds::default();
        }
        let (windows_h, groups_h) = self.list_heights();
        let has_windows = windows_h.is_some();
        DockListScrollBounds {
            open_surfaces: windows_h
                .map_or_else(DockViewportBounds::default, |h| self.window_list(h)),
            hidden_terminals: groups_h.map_or_else(DockViewportBounds::default, |h| {
                self.group_list(h, has_windows)
            }),
            live_apps: DockViewportBounds::default(),
        }
    }

    /// Heights of the two list boxes. `OTHER WINDOWS` is omitted when `model.surfaces` is empty;
    /// when both lists are present, `GROUPS` takes what windows leave when both fit, and at most
    /// 62% or the spare room when they don't.
    fn list_heights(&self) -> (Option<f32>, Option<f32>) {
        let model = self.model;
        let has_windows = !model.surfaces.is_empty();
        let has_groups = !model.hidden_terminals.is_empty();
        let heading_h = self.caption_h + 4.0;
        let groups_heading_h = GROUPS_HEADER_H + 4.0;
        let groups_chrome_h = 13.0 + groups_heading_h;
        let quiet = self.quiet();
        let (min_windows, min_groups) = if quiet {
            (self.quiet_min_list_height(), self.quiet_min_list_height())
        } else {
            (box_height(1, WINDOW_ROW_H), box_height(1, GROUP_ROW_H))
        };
        let avail = (self.max_y - self.y).max(0.0);

        match (has_windows, has_groups) {
            (false, false) => (None, None),
            (false, true) => {
                if avail < groups_heading_h {
                    (None, None)
                } else {
                    (None, Some((avail - groups_heading_h).max(0.0)))
                }
            }
            (true, false) => (Some((avail - heading_h).max(0.0)), None),
            (true, true) => {
                if avail < heading_h + min_windows + groups_chrome_h + min_groups {
                    return (Some((avail - heading_h).max(0.0)), None);
                }
                let budget = (avail - heading_h - groups_chrome_h).max(0.0);
                let (windows, groups) = if quiet {
                    (self.quiet_windows_height(), self.quiet_groups_height())
                } else {
                    (
                        box_height(model.surfaces.len().max(1), WINDOW_ROW_H),
                        box_height(model.hidden_terminals.len(), GROUP_ROW_H),
                    )
                };
                let max_groups = (budget - min_windows).max(min_groups);
                let spare = budget - windows.max(min_windows);
                let wanted = if windows + groups <= budget {
                    spare
                } else {
                    let share = (budget * 0.62).max(min_groups);
                    groups.min(share.max(spare.max(min_groups)))
                };
                let groups_h = wanted.clamp(min_groups, max_groups);
                (Some((budget - groups_h).max(min_windows)), Some(groups_h))
            }
        }
    }

    fn window_list(&mut self, h: f32) -> DockViewportBounds {
        let model = self.model;
        let total = model.surfaces.len();
        self.heading("OTHER WINDOWS", &total.to_string());
        self.y += self.caption_h + 4.0;
        if self.quiet() {
            return self.quiet_window_list(h);
        }
        let content_height = box_height(total, WINDOW_ROW_H);
        let mut viewport_height = 0.0;
        if let Some(vp) = self.list_region(h, "dock:surface_list") {
            viewport_height = vp[3];
            let max_scroll = (content_height - vp[3]).max(0.0);
            let scroll = clean_scroll_offset(model.surface_scroll_px, max_scroll);
            let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
            let row_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);
            let (first, end) = visible_index_range(total, scroll, vp[3], WINDOW_ROW_H);
            let pitch = WINDOW_ROW_H + ROW_GAP;
            self.begin_clip(vp, end.saturating_sub(first));
            for i in first..end {
                let ry = vp[1] + LIST_PAD_Y + i as f32 * pitch - scroll;
                self.window_row([vp[0], ry, row_w, WINDOW_ROW_H], &model.surfaces[i]);
            }
            self.end_clip();
            if has_sb {
                let _ = self
                    .canvas
                    .paint_scrollbar(vp, content_height, scroll, self.theme, 0.28);
            }
        }
        self.y += h;
        DockViewportBounds {
            content_height,
            viewport_height,
        }
    }

    fn group_list(&mut self, h: f32, draw_top_divider: bool) -> DockViewportBounds {
        let model = self.model;
        let total = model.hidden_terminals.len();
        if draw_top_divider {
            self.y += 6.0;
            self.divider();
            self.y += 7.0;
        }
        self.groups_header();
        if self.quiet() {
            return self.quiet_group_list(h);
        }
        let content_height = box_height(total, GROUP_ROW_H);
        let mut viewport_height = 0.0;
        if let Some(vp) = self.list_region(h, "dock:hidden_list") {
            viewport_height = vp[3];
            let max_scroll = (content_height - vp[3]).max(0.0);
            let scroll = clean_scroll_offset(model.hidden_scroll_px, max_scroll);
            let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
            let row_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);
            let (first, end) = visible_index_range(total, scroll, vp[3], GROUP_ROW_H);
            let pitch = GROUP_ROW_H + ROW_GAP;
            self.begin_clip(vp, end.saturating_sub(first));
            for idx in first..end {
                let ry = vp[1] + LIST_PAD_Y + idx as f32 * pitch - scroll;
                let rect = [vp[0], ry, row_w, GROUP_ROW_H];
                let entry = &model.hidden_terminals[idx];
                if entry.machine.is_some() {
                    self.machine_row(rect, entry);
                } else {
                    let hidden_only = is_hidden_only_group(&model.hidden_terminals, idx, entry);
                    self.group_row(rect, entry, hidden_only);
                }
            }
            self.end_clip();
            if has_sb {
                let _ = self
                    .canvas
                    .paint_scrollbar(vp, content_height, scroll, self.theme, 0.28);
            }
        }
        DockViewportBounds {
            content_height,
            viewport_height,
        }
    }

    /// `GROUPS` heading on the left with compact borderless Row Style + Sort + Hidden toggle pills
    /// on the right.
    fn groups_header(&mut self) {
        let t = self.theme;
        let model = self.model;
        let row = [self.x, self.y, self.w, GROUPS_HEADER_H];
        let label = "GROUPS";
        let label_w = self.theme.text_width(label, self.caption_px);
        let min_left = self.x + label_w + 6.0;
        let right = self.x + self.w;
        let avail = (right - min_left).max(0.0);

        self.text_in(label, self.x, row, label_w + 2.0, self.caption_style());

        if avail >= 28.0 {
            let sort_raw = model.group_sort_label.trim();
            let sort_label = if sort_raw.is_empty() {
                "Host"
            } else {
                sort_raw
            };
            let style_label = model.row_style.short_label();
            let active = model.show_hidden_terminals;
            let hidden_pad = if active { (8.0, 5.0) } else { (5.0, 5.0) };
            let hidden_pad_sum = hidden_pad.0 + hidden_pad.1;
            let full_hidden_cols = if model.hidden_terminal_count > 0 {
                7 + decimal_digits(model.hidden_terminal_count)
            } else {
                6
            };
            let compact_hidden_cols = if model.hidden_terminal_count > 0 {
                4 + decimal_digits(model.hidden_terminal_count)
            } else {
                3
            };
            let full_hidden_w =
                self.theme.cols_width(full_hidden_cols, self.caption_px) + hidden_pad_sum;
            let compact_hidden_w =
                self.theme.cols_width(compact_hidden_cols, self.caption_px) + hidden_pad_sum;
            let sort_w_ideal = self.theme.text_width(sort_label, self.caption_px) + 10.0;
            let style_w_ideal = self.theme.text_width(style_label, self.caption_px) + 10.0;
            let pill_gap = 4.0;

            let all_three_full =
                full_hidden_w + pill_gap + sort_w_ideal + pill_gap + style_w_ideal <= avail;
            let all_three_compact =
                compact_hidden_w + pill_gap + sort_w_ideal + pill_gap + style_w_ideal <= avail;
            let two_full = full_hidden_w + pill_gap + sort_w_ideal <= avail;

            let use_full_hidden = all_three_full || (!all_three_compact && two_full);
            let hidden_owned = if model.hidden_terminal_count > 0 {
                let prefix = if use_full_hidden { "Hidden " } else { "Hid " };
                Some(join_prefix_u64(prefix, model.hidden_terminal_count as u64))
            } else {
                None
            };
            let hidden_text =
                hidden_owned
                    .as_deref()
                    .unwrap_or(if use_full_hidden { "Hidden" } else { "Hid" });
            let (mut hidden_w, mut sort_w) = if use_full_hidden {
                (full_hidden_w, sort_w_ideal)
            } else {
                (compact_hidden_w, sort_w_ideal)
            };

            let combined_two = hidden_w + pill_gap + sort_w;
            if combined_two > avail && avail > pill_gap + 24.0 {
                let scale = (avail - pill_gap) / combined_two;
                hidden_w = (hidden_w * scale).max(20.0);
                sort_w = (avail - pill_gap - hidden_w).max(16.0);
            } else {
                hidden_w = hidden_w.min(avail);
            }

            let hidden_x = (right - hidden_w).max(min_left);
            let hidden_look = if active {
                (
                    Ink {
                        fill: t.accent.with_alpha(0.18),
                        border: Color([0.0; 4]),
                        text: t.accent.with_alpha(0.98),
                    },
                    0.0,
                )
            } else {
                (
                    Ink {
                        fill: t.bg_panel.with_alpha(0.55),
                        border: Color([0.0; 4]),
                        text: t.text_muted.with_alpha(0.82),
                    },
                    0.0,
                )
            };
            if let Some(r) = self.pill(
                [hidden_x, self.y, hidden_w, GROUPS_HEADER_H],
                "dock:toggle_hidden_terminals",
                (hidden_text, self.caption_px),
                hidden_pad,
                hidden_look,
            ) {
                if active && r[2] > 10.0 {
                    self.side_bar(r, (3.0, 4.0), t.accent);
                }
            }

            let sort_right = hidden_x - pill_gap;
            if sort_right - min_left >= 18.0 {
                let sw = sort_w.min(sort_right - min_left);
                let sort_x = sort_right - sw;
                let quiet_pill_look = (
                    Ink {
                        fill: t.bg_raised.with_alpha(0.50),
                        border: Color([0.0; 4]),
                        text: t.text_muted.with_alpha(0.92),
                    },
                    0.0,
                );
                self.pill(
                    [sort_x, self.y, sw, GROUPS_HEADER_H],
                    "dock:cycle_group_sort",
                    (sort_label, self.caption_px),
                    (4.0, 4.0),
                    quiet_pill_look,
                );

                // Compact 1-click row-style toggle pill (`Cards` / `2-line` / `Adapt` /
                // `Compact` / `Classic`) sits left of `Host` and omits cleanly on ultra-narrow
                // docks so neither text nor pills collide.
                let style_right = sort_x - pill_gap;
                let style_avail = style_right - min_left;
                if style_avail >= 28.0 {
                    let stw = style_w_ideal.min(style_avail);
                    let style_x = style_right - stw;
                    self.pill(
                        [style_x, self.y, stw, GROUPS_HEADER_H],
                        "dock:cycle_row_style",
                        (style_label, self.caption_px),
                        (4.0, 4.0),
                        quiet_pill_look,
                    );
                }
            }
        }

        self.y += GROUPS_HEADER_H + 4.0;
    }

    /// Lightweight calm Machine section header (`▾ ● WORKSTATION  [DESK] [VIRT] [+]`).
    pub(super) fn machine_row(&mut self, rect: [f32; 4], entry: &DockHiddenTerminalEntry) {
        let t = self.theme;
        let folded = entry.machine.unwrap_or(false);
        let online = entry.open;
        let fill = if self.quiet() {
            // A quiet header has no box: its name, a size up, is the heading.
            self.quiet_header_fill(
                &[
                    "dock:machine:",
                    "dock:spawn_host:",
                    "dock:stream_desk:",
                    "dock:stream_virtual:",
                ],
                &entry.termd_id,
            )
        } else if online {
            t.bg_panel.with_alpha(0.42)
        } else {
            t.bg_panel.with_alpha(0.18)
        };
        let Some(r) = self.row_box(rect, (fill, Color([0.0; 4]), 0.0), 0.0) else {
            return;
        };
        self.hit(join_prefix_str("dock:machine:", &entry.termd_id), r);

        let mut row = Row {
            rect: r,
            left: r[0] + 6.0,
            right: r[0] + r[2] - 4.0,
            tag_h: (r[3] - 10.0).max(12.0),
        };
        self.end_button(
            &mut row,
            EndButton {
                id: join_prefix_str("dock:spawn_host:", &entry.termd_id),
                label: "+",
                max_px: self.small_px,
                wide: false,
                ink: Ink {
                    fill: t.bg_raised.with_alpha(0.45),
                    border: Color([0.0; 4]),
                    text: if online {
                        t.accent.with_alpha(0.92)
                    } else {
                        t.text_muted.with_alpha(0.60)
                    },
                },
                border_width: 0.0,
            },
        );
        if online && !entry.is_local {
            if row.right - row.left >= 148.0 {
                self.end_button(
                    &mut row,
                    EndButton {
                        id: join_prefix_str("dock:stream_virtual:", &entry.termd_id),
                        label: "VIRT",
                        max_px: self.caption_px,
                        wide: true,
                        ink: Ink {
                            fill: t.bg_raised.with_alpha(0.50),
                            border: Color([0.0; 4]),
                            text: t.text_muted.with_alpha(0.92),
                        },
                        border_width: 0.0,
                    },
                );
            }
            if row.right - row.left >= 110.0 {
                self.end_button(
                    &mut row,
                    EndButton {
                        id: join_prefix_str("dock:stream_desk:", &entry.termd_id),
                        label: "DESK",
                        max_px: self.caption_px,
                        wide: true,
                        ink: Ink {
                            fill: t.accent.with_alpha(0.18),
                            border: Color([0.0; 4]),
                            text: t.accent.with_alpha(0.95),
                        },
                        border_width: 0.0,
                    },
                );
            }
        }

        let w = (row.right - row.left).max(0.0);
        if w <= 8.0 {
            return;
        }
        let chevron = if folded { "▸" } else { "▾" };
        let chev_w = DEPTH_STEP;
        self.text_in(
            chevron,
            row.left,
            row.rect,
            chev_w,
            self.tag_style(t.text_muted.with_alpha(0.75)),
        );
        row.left += chev_w;

        // The name in the size of the rows under it, then its state: a dot (green online,
        // grey offline) and `local` or `offline`.
        let name_avail = (row.right - row.left).max(0.0);
        if name_avail <= 4.0 {
            return;
        }
        let raw_name = if entry.title.trim().is_empty() {
            entry.termd_id.trim()
        } else {
            entry.title.trim()
        };
        let host_label = raw_name.to_ascii_uppercase();
        let host_color = if online {
            t.text_primary.with_alpha(0.92)
        } else {
            t.text_muted.with_alpha(0.65)
        };
        let host_style = TextStyle {
            px: if self.quiet() {
                self.body_px
            } else {
                self.small_px
            },
            color: host_color,
            z: 0.22,
        };

        let tag = if !entry.subtitle.trim().is_empty() {
            entry.subtitle.trim()
        } else if !online {
            "offline"
        } else if entry.is_local {
            "local"
        } else {
            ""
        };
        let dot_size = 6.0_f32.min(row.rect[3] - 6.0).max(2.0);
        let tag_w = self.theme.text_width(tag, self.caption_px);
        let state_w = dot_size + if tag.is_empty() { 0.0 } else { 5.0 + tag_w };
        let host_w = self.theme.text_width(&host_label, host_style.px);
        // The state follows the name when both fit, and gives way to the name when not.
        let name_w = if host_w + 8.0 + state_w <= name_avail {
            host_w
        } else if name_avail > state_w + 8.0 + 24.0 {
            name_avail - state_w - 8.0
        } else {
            self.text_in(&host_label, row.left, row.rect, name_avail, host_style);
            return;
        };
        self.text_in(&host_label, row.left, row.rect, name_w, host_style);
        let dot_x = row.left + name_w.min(host_w) + 8.0;
        let dot_y = row.rect[1] + (row.rect[3] - dot_size) * 0.5;
        let dot_color = if online {
            ONLINE_DOT
        } else {
            t.text_muted.with_alpha(0.45)
        };
        self.boxed(
            [dot_x, dot_y, dot_size, dot_size],
            BoxStyle::flat(dot_color, dot_size * 0.5, 0.18),
        );
        if !tag.is_empty() {
            let tag_style = self.tag_style(t.text_muted.with_alpha(0.62));
            self.text_in(tag, dot_x + dot_size + 5.0, row.rect, tag_w, tag_style);
        }
    }

    /// Open, borderless scroll region on the dock canvas (registers the wheel-scroll hit box).
    pub(super) fn list_region(&mut self, h: f32, id: &str) -> Option<[f32; 4]> {
        let r = clip_to_bounds([self.x, self.y, self.w, h], self.bounds)?;
        self.hit(id, r);
        Some(r)
    }

    fn window_row(&mut self, rect: [f32; 4], entry: &DockSurfaceEntry) {
        let t = self.theme;
        let armed = armed_progress(entry.kill_armed_progress);
        let no_border = Color([0.0; 4]);
        let look = if armed > 0.0 {
            (Color([0.95, 0.25, 0.12, 0.24]), HAZARD, 1.25)
        } else if entry.urgent {
            (t.border_urgent.with_alpha(URGENT_TINT), no_border, 0.0)
        } else if entry.focused {
            (t.bg_selected.with_alpha(0.88), no_border, 0.0)
        } else if entry.on_active_workspace {
            (t.bg_panel.with_alpha(0.45), no_border, 0.0)
        } else {
            (t.bg_panel.with_alpha(0.22), no_border, 0.0)
        };
        let Some(r) = self.row_box(rect, look, armed) else {
            return;
        };
        self.hit(join_prefix_u64("dock:win:", entry.window_id), r);

        let bar = if armed > 0.0 {
            Some(HAZARD_BAR)
        } else if entry.urgent {
            Some(t.border_urgent)
        } else {
            entry.focused.then_some(t.accent)
        };
        if let Some(color) = bar.filter(|_| r[2] > 12.0) {
            self.side_bar(r, (2.5, 5.0), color);
        }

        let mut row = Row {
            rect: r,
            left: r[0] + if bar.is_some() { 8.0 } else { 6.0 },
            right: r[0] + r[2] - 4.0,
            tag_h: (r[3] - 10.0).max(12.0),
        };
        self.close_button(&mut row, entry);
        self.window_tag(&mut row, entry);
        self.kind_badge(&mut row, entry);
        self.window_title(&row, entry, armed > 0.0);
    }

    pub(super) fn close_button(&mut self, row: &mut Row, entry: &DockSurfaceEntry) {
        let t = self.theme;
        let button = EndButton {
            id: join_prefix_u64("dock:close:", entry.window_id),
            label: "×",
            max_px: self.small_px,
            wide: false,
            ink: Ink {
                fill: if entry.focused {
                    t.bg_raised.with_alpha(0.35)
                } else {
                    Color([0.0; 4])
                },
                border: Color([0.0; 4]),
                text: if entry.focused {
                    t.text_primary.with_alpha(0.82)
                } else {
                    t.text_muted.with_alpha(0.75)
                },
            },
            border_width: 0.0,
        };
        self.end_button(row, button);
    }

    /// The window's status, or the workspace it is on when that isn't the active one.
    fn window_tag(&mut self, row: &mut Row, entry: &DockSurfaceEntry) {
        if let Some((label, color)) = &entry.status_badge {
            if !label.trim().is_empty() {
                let title_w = self.theme.text_width(&entry.title, self.small_px);
                return self.status_tag(row, label, *color, title_w);
            }
        }
        if !entry.on_active_workspace && !entry.workspace_name.is_empty() {
            let ink = Ink {
                fill: self.theme.bg_raised.with_alpha(0.55),
                border: Color([0.0; 4]),
                text: self.theme.text_muted,
            };
            let label = join_prefix_str("@", &entry.workspace_name);
            self.tag(row, &label, (20.0, 52.0), 44.0, ink);
        }
    }

    /// What the window is (`TERM`, `REPO`, `APP`...), at the left.
    fn kind_badge(&mut self, row: &mut Row, entry: &DockSurfaceEntry) {
        let label = &entry.kind_badge;
        if label.is_empty() || row.right - row.left <= 68.0 {
            return;
        }
        let t = self.theme;
        let ink = if entry.focused {
            Ink {
                fill: t.accent.with_alpha(0.16),
                border: Color([0.0; 4]),
                text: t.accent,
            }
        } else {
            Ink {
                fill: t.bg_raised.with_alpha(0.55),
                border: Color([0.0; 4]),
                text: t.text_muted,
            }
        };
        // One column for every kind (`APP`, `REPO`, `TERM`: four letters at most), so the
        // titles after it start at one edge; a longer kind is fitted to it.
        let w = self.theme.cols_width(KIND_BADGE_COLS, self.caption_px) + 8.0;
        let label = self.theme.fit(label, w - 8.0, self.caption_px);
        let label_w = self.theme.text_width(&label, self.caption_px);
        if let Some(r) = self.tag_box(row, row.left, w, ink) {
            let x = r[0] + (r[2] - label_w).max(0.0) * 0.5;
            let style = self.tag_style(ink.text);
            self.text_in(label, x, r, (r[2] - 8.0).max(0.0), style);
        }
        row.left += w + 5.0;
    }

    fn window_title(&mut self, row: &Row, entry: &DockSurfaceEntry, armed: bool) {
        let w = (row.right - row.left).max(0.0);
        if w <= 6.0 {
            return;
        }
        let prefix = if entry.floating {
            "[F] "
        } else if entry.inactive_tab {
            "[T] "
        } else {
            ""
        };
        let title = if entry.title.trim().is_empty() {
            if prefix.is_empty() {
                join_prefix_u64("Window #", entry.window_id)
            } else {
                format!("{prefix}Window #{}", entry.window_id)
            }
        } else if prefix.is_empty() {
            entry.title.clone()
        } else {
            join_prefix_str(prefix, &entry.title)
        };
        let color = if entry.focused || armed {
            self.theme.text_primary
        } else if entry.on_active_workspace {
            self.theme.text_primary.with_alpha(0.84)
        } else {
            self.theme.text_muted
        };
        let style = self.title_style(color, 0.22);
        self.text_in(title, row.left, row.rect, w, style);
    }

    /// A group's header (a click folds it) or one of its indented terminals (a click opens it,
    /// or focuses its window).
    pub(super) fn group_row(
        &mut self,
        rect: [f32; 4],
        entry: &DockHiddenTerminalEntry,
        hidden_only: bool,
    ) {
        let t = self.theme;
        let armed = armed_progress(entry.kill_armed_progress);
        let header = entry.group.is_some();
        let window = entry.window.as_ref();
        // `indented`: under a machine's header. A terminal is one level under its group.
        // A header's chevron is 6 px into its row and a terminal's title 8 px (past its rail):
        // a terminal's row starts 2 px early, so its title is under its group's name.
        let depth = usize::from(entry.indented) + usize::from(!header);
        let inset = if header || depth == 0 { 0.0 } else { 2.0 };
        let indent = (DEPTH_STEP * depth as f32 - inset).min((rect[2] * 0.2).max(0.0));
        let row_rect = if indent > 0.0 {
            [
                rect[0] + indent,
                rect[1],
                (rect[2] - indent).max(0.0),
                rect[3],
            ]
        } else {
            rect
        };
        let no_border = Color([0.0; 4]);
        let look = if armed > 0.0 {
            (Color([0.95, 0.22, 0.12, 0.24]), HAZARD, 1.25)
        } else if header && self.quiet() {
            let fill = self.quiet_header_fill(
                &["dock:group:", "dock:spawn_group:", "dock:stop_group:"],
                &entry.termd_id,
            );
            (fill, no_border, 0.0)
        } else if header {
            let alpha = if hidden_only { 0.36 } else { 0.72 };
            (t.bg_panel.with_alpha(alpha), no_border, 0.0)
        } else if window.is_some_and(|w| w.urgent) {
            (t.border_urgent.with_alpha(URGENT_TINT), no_border, 0.0)
        } else if window.is_some_and(|w| w.focused) {
            (t.bg_selected.with_alpha(0.88), no_border, 0.0)
        } else if entry.open {
            (t.bg_panel.with_alpha(0.30), no_border, 0.0)
        } else {
            (no_border, no_border, 0.0)
        };
        let Some(r) = self.row_box(row_rect, look, armed) else {
            return;
        };
        let prefix = if header {
            "dock:group:"
        } else {
            "dock:attach:"
        };
        self.hit(join_prefix_str(prefix, &entry.termd_id), r);

        if !header && r[2] > 12.0 {
            let color = if armed > 0.0 {
                HAZARD_BAR
            } else if window.is_some_and(|w| w.urgent) {
                t.border_urgent
            } else if window.is_some_and(|w| w.focused) {
                t.accent
            } else if entry.open {
                t.accent.with_alpha(0.45)
            } else {
                t.text_muted.with_alpha(0.25)
            };
            self.side_bar(r, (2.0, 5.0), color);
        }

        let mut row = Row {
            rect: r,
            left: r[0] + if header { 6.0 } else { 8.0 },
            right: r[0] + r[2] - 4.0,
            tag_h: (r[3] - 10.0).max(12.0),
        };
        // An open window's × hides it, as in `OTHER WINDOWS`; a terminal without one is killed,
        // and a group stopped (one that isn't running has nothing to stop). Every group header
        // also carries a subtle `+` pill right beside `stop` to spawn a shell in that group/host.
        match (window, armed > 0.0) {
            (Some(w), false) => self.close_button(&mut row, w),
            (_, armed) if !header || entry.open => self.kill_button(&mut row, entry, armed),
            _ => {}
        }
        if header && armed == 0.0 {
            self.spawn_group_button(&mut row, entry);
        }
        let badge = entry
            .status_badge
            .as_ref()
            .map(|(l, c)| (l.as_str(), *c))
            .or_else(|| entry.new.then_some(("new", t.accent.0)));
        if let Some((label, color)) = badge {
            if !label.trim().is_empty() {
                // An agent in error is urgent, whatever colour its pill came with.
                let color = match entry.agent.as_ref().map(|a| a.state) {
                    Some(DockAgentState::Error) => DockAgentState::Error.color(t).0,
                    _ => color,
                };
                let title_w = self.theme.text_width(&entry.title, self.small_px);
                self.status_tag(&mut row, label, color, title_w);
            }
        } else if let Some(w) = window {
            self.window_tag(&mut row, w);
        }
        self.group_title(&row, entry, armed > 0.0, hidden_only);
    }

    /// Kills a terminal or stops a whole group: the first click arms it, the second does it.
    pub(super) fn kill_button(
        &mut self,
        row: &mut Row,
        entry: &DockHiddenTerminalEntry,
        armed: bool,
    ) {
        let t = self.theme;
        let header = entry.group.is_some();
        let wide = (armed || header) && row.rect[2] > 84.0;
        let (label, max_px, ink, border_width) = if armed {
            let ink = Ink {
                fill: Color([0.92, 0.20, 0.14, 0.92]),
                border: Color([1.0, 0.76, 0.18, 1.0]),
                text: t.text_primary,
            };
            (if wide { "KILL" } else { "!" }, self.caption_px, ink, 1.25)
        } else if wide {
            let ink = Ink {
                fill: t.bg_raised.with_alpha(0.45),
                border: Color([0.0; 4]),
                text: t.text_muted.with_alpha(0.82),
            };
            ("stop", self.caption_px, ink, 0.0)
        } else {
            // Subtle warm-tinted floating × distinguishes killing a hidden terminal from hiding.
            let ink = Ink {
                fill: Color([0.0; 4]),
                border: Color([0.0; 4]),
                text: Color([0.88, 0.50, 0.40, 0.80]),
            };
            ("×", self.small_px, ink, 0.0)
        };
        let prefix = if header {
            "dock:stop_group:"
        } else {
            "dock:kill_hidden:"
        };
        let button = EndButton {
            id: join_prefix_str(prefix, &entry.termd_id),
            label,
            max_px,
            wide,
            ink,
            border_width,
        };
        self.end_button(row, button);
    }

    /// Subtle `+` pill on every `GROUPS` header row (local or remote `ns@host`) to spawn a shell.
    fn spawn_group_button(&mut self, row: &mut Row, entry: &DockHiddenTerminalEntry) {
        let t = self.theme;
        let button = EndButton {
            id: join_prefix_str("dock:spawn_group:", &entry.termd_id),
            label: "+",
            max_px: self.small_px,
            wide: false,
            ink: Ink {
                fill: t.bg_raised.with_alpha(0.45),
                border: Color([0.0; 4]),
                text: t.accent.with_alpha(0.92),
            },
            border_width: 0.0,
        };
        self.end_button(row, button);
    }

    /// One line: group header (`▸ name  count`) or terminal (`title` + shortened path at right).
    fn group_title(
        &mut self,
        row: &Row,
        entry: &DockHiddenTerminalEntry,
        armed: bool,
        hidden_only: bool,
    ) {
        let mut w = (row.right - row.left).max(0.0);
        if w <= 6.0 {
            return;
        }
        let t = self.theme;
        let subtitle = entry.subtitle.trim();
        if let Some(folded) = entry.group {
            let chevron = if folded { "▸" } else { "▾" };
            let chev_w = DEPTH_STEP;
            let chev_style = self.tag_style(t.text_muted.with_alpha(0.75));
            self.text_in(chevron, row.left, row.rect, chev_w, chev_style);

            let name_x = row.left + chev_w;
            let name_avail = (w - chev_w).max(0.0);
            if name_avail <= 4.0 {
                return;
            }
            let name_style = self.title_style(
                if armed {
                    t.text_primary
                } else if hidden_only {
                    t.text_muted.with_alpha(0.84)
                } else {
                    t.text_primary.with_alpha(0.92)
                },
                0.22,
            );
            let fallback_hidden = (subtitle.is_empty() && entry.hidden_count > 0)
                .then(|| join_u64_suffix(entry.hidden_count as u64, " hidden"));
            let effective_sub = fallback_hidden.as_deref().unwrap_or(subtitle);
            if !effective_sub.is_empty() {
                let sub_w = self.theme.text_width(effective_sub, self.caption_px);
                let name_w = self.theme.text_width(&entry.title, self.small_px);
                let sub_style = self.tag_style(t.text_muted.with_alpha(0.68));
                if name_w + 8.0 + sub_w <= name_avail {
                    self.text_in(&entry.title, name_x, row.rect, name_w + 2.0, name_style);
                    self.text_in(
                        effective_sub,
                        name_x + name_w + 8.0,
                        row.rect,
                        sub_w + 2.0,
                        sub_style,
                    );
                    return;
                } else if name_avail > sub_w + 24.0 {
                    let clip_w = (name_avail - sub_w - 6.0).max(0.0);
                    self.text_in(&entry.title, name_x, row.rect, clip_w, name_style);
                    self.text_in(
                        effective_sub,
                        row.left + w - sub_w,
                        row.rect,
                        sub_w + 2.0,
                        sub_style,
                    );
                    return;
                }
            }
            self.text_in(&entry.title, name_x, row.rect, name_avail, name_style);
            return;
        }

        let raw_title = if entry.title.trim().is_empty() {
            entry.termd_id.as_str()
        } else {
            entry.title.as_str()
        };
        let title = match entry.window.as_ref() {
            Some(w) if w.floating => join_prefix_str("[F] ", raw_title),
            Some(w) if w.inactive_tab => join_prefix_str("[T] ", raw_title),
            _ => raw_title.to_owned(),
        };
        let room = w - self.theme.text_width(&title, self.small_px) - 10.0;
        let char_w = self.theme.cols_width(1, self.caption_px);
        let max_cols = if room > 0.0 && char_w > 0.0 {
            (room / char_w) as usize
        } else {
            0
        };
        if let Some((path, cols)) = shorten_path(subtitle, max_cols) {
            let path_w = self.theme.cols_width(cols, self.caption_px);
            let style = self.tag_style(t.text_muted.with_alpha(0.68));
            let x = row.left + w - path_w;
            self.text_in(path, x, row.rect, path_w + 2.0, style);
            w -= path_w + 8.0;
        }
        let color = if armed || entry.window.as_ref().is_some_and(|w| w.focused) {
            t.text_primary
        } else if entry.open {
            t.text_primary.with_alpha(0.86)
        } else {
            t.text_muted.with_alpha(0.88)
        };
        let style = self.title_style(color, 0.22);
        self.text_in(title, row.left, row.rect, w, style);
    }

    /// A row's `(fill, border, border width)` box, with a bar that runs out while a kill is armed.
    pub(super) fn row_box(
        &mut self,
        rect: [f32; 4],
        look: (Color, Color, f32),
        armed: f32,
    ) -> Option<[f32; 4]> {
        self.row_box_with_radius(rect, look, armed, self.theme.radius_sm)
    }

    /// Like [`Self::row_box`], using an explicit corner `radius` (e.g. raised `Cards` rows).
    pub(super) fn row_box_with_radius(
        &mut self,
        rect: [f32; 4],
        (fill, border, border_width): (Color, Color, f32),
        armed: f32,
        radius: f32,
    ) -> Option<[f32; 4]> {
        let r = if fill.0[3] > 0.0 || (border_width > 0.0 && border.0[3] > 0.0) {
            let style = BoxStyle {
                fill,
                border,
                border_width,
                radius,
                z: 0.1,
            };
            self.boxed(rect, style)?
        } else {
            self.clip_rect(rect)?
        };
        if armed > 0.0 && r[2] > 6.0 && r[3] > 6.0 {
            let w = ((r[2] - 4.0) * armed).max(2.0);
            self.boxed(
                [r[0] + 2.0, r[1] + r[3] - 3.0, w, 2.5],
                BoxStyle::flat(HAZARD_BAR.with_alpha(0.95), 1.0, 0.18),
            );
        }
        Some(r)
    }

    /// Painted after its row's own hit box, so it wins the click.
    fn end_button(&mut self, row: &mut Row, button: EndButton) {
        let h = (row.rect[3] - 8.0).clamp(12.0, 18.0);
        let w = if button.wide { 34.0 } else { h };
        if row.right - w <= row.left + 24.0 {
            return;
        }
        let x = row.right - w;
        let y = row.rect[1] + (row.rect[3] - h) * 0.5;
        // A quiet row's buttons are their glyph alone; an armed kill keeps its warning box.
        let boxed = button.border_width > 0.0 && button.ink.border.0[3] > 0.0;
        let r = if boxed || (button.ink.fill.0[3] > 0.0 && !self.quiet()) {
            let style = BoxStyle {
                fill: button.ink.fill,
                border: button.ink.border,
                border_width: button.border_width,
                radius: 3.0,
                z: 0.16,
            };
            self.boxed([x, y, w, h], style)
        } else {
            self.clip_rect([x, y, w, h])
        };
        if let Some(r) = r {
            let px = button.max_px.min(r[3] * 0.72).max(8.0);
            let spare = (r[2] - self.theme.text_width(button.label, px)).max(0.0);
            let style = TextStyle {
                px,
                color: button.ink.text,
                z: 0.25,
            };
            // Centred in its box; a quiet button has none, so its glyph ends where the box
            // would: on the edge the rows' captions end on.
            let inset = if boxed || !self.quiet() {
                spare * 0.5
            } else {
                spare
            };
            self.text_in(button.label, r[0] + inset, r, r[2], style);
            self.hit(button.id, r);
        }
        row.right = x - 4.0;
    }

    /// A status pill at the right of `row`. It is never cut: `name: STATUS` is shown whole
    /// when the row's title, `title_w` wide, still fits beside it, and as `STATUS` alone when
    /// it does not.
    fn status_tag(&mut self, row: &mut Row, label: &str, color: [f32; 4], title_w: f32) {
        let color = Color(clean_color(color));
        let ink = Ink {
            fill: color.with_alpha(0.16),
            border: Color([0.0; 4]),
            text: color.with_alpha(0.95),
        };
        let whole = label.trim();
        let whole_w = self.theme.text_width(whole, self.caption_px) + 8.0;
        let fits = whole_w <= NAMED_PILL_MAX_W && row.left + title_w + 4.0 + whole_w <= row.right;
        let label = if fits { whole } else { status_word(whole) };
        self.tag(row, label, (22.0, f32::MAX), 24.0, ink);
    }

    /// A tag at the right of `row`, when that leaves the title more than `room`.
    fn tag(&mut self, row: &mut Row, label: &str, limits: (f32, f32), room: f32, ink: Ink) {
        let w = (self.theme.text_width(label, self.caption_px) + 8.0).clamp(limits.0, limits.1);
        if row.right - w <= row.left + room {
            return;
        }
        let x = row.right - w;
        if let Some(r) = self.tag_box(row, x, w, ink) {
            let style = self.tag_style(ink.text);
            self.text_in(label, r[0] + 4.0, r, (r[2] - 8.0).max(0.0), style);
        }
        row.right = x - 4.0;
    }

    fn tag_box(&mut self, row: &Row, x: f32, w: f32, ink: Ink) -> Option<[f32; 4]> {
        let y = row.rect[1] + (row.rect[3] - row.tag_h) * 0.5;
        self.boxed([x, y, w, row.tag_h], BoxStyle::flat(ink.fill, 3.0, 0.15))
    }

    pub(super) fn tag_style(&self, color: Color) -> TextStyle {
        TextStyle {
            px: self.caption_px,
            color,
            z: 0.22,
        }
    }

    fn title_style(&self, color: Color, z: f32) -> TextStyle {
        TextStyle {
            px: self.small_px,
            color,
            z,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_path_counts_display_columns_for_cjk_and_emoji() {
        let check = |path: &str, max_cols: usize, expected: Option<&str>| {
            let got = shorten_path(path, max_cols);
            assert_eq!(got.as_ref().map(|(s, _)| s.as_str()), expected);
            if let Some((s, cols)) = got {
                assert_eq!(cols, display_width(&s));
                assert!(cols <= max_cols);
            }
        };
        // "~/漢語/app" has 8 scalars but 10 display columns (2 wide CJK chars).
        check("~/漢語/app", 10, Some("~/漢語/app"));
        check("~/漢語/app", 8, Some("…/app"));
        // "~/👨‍👩‍👧/a" has 9 scalars but only 6 display columns.
        check("~/👨‍👩‍👧/a", 6, Some("~/👨‍👩‍👧/a"));
        check("~/👨‍👩‍👧/a", 5, Some("…/a"));
        check("/home/user/dev/glyph3d-rs/crates/glyph-ui", 0, None);
        check("/home/user/dev/glyph3d-rs/crates/glyph-ui", 1, None);
        check(
            "/home/user/dev/glyph3d-rs/crates/glyph-ui",
            10,
            Some("…/glyph-ui"),
        );
    }
}
