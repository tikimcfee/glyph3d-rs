//! The dock's two scrolling lists: the other windows, and the groups with their terminals.

use super::painter::{BoxStyle, Ink, Painter, TextStyle, SECTION_GAP};
use super::{clamp_surface_scroll, DockHiddenTerminalEntry, DockListCapacities, DockSurfaceEntry};
use crate::display_width::display_width;
use crate::draw::{approx_text_width, clean_color, clip_to_bounds};
use crate::theme::Color;

const LIST_PAD_Y: f32 = 2.0;
const ROW_GAP: f32 = 3.0;
const CHILD_INDENT: f32 = 8.0;
const WINDOW_ROW_H: f32 = 28.0;
const GROUP_ROW_H: f32 = 24.0;

/// Border of anything that ends a terminal, and the bars of a row whose kill is armed.
const HAZARD: Color = Color([0.98, 0.48, 0.14, 1.0]);
const HAZARD_BAR: Color = Color([1.0, 0.72, 0.12, 1.0]);

/// Which rows of a list show in a box of a given height.
struct Page {
    start: usize,
    end: usize,
    total: usize,
    capacity: usize,
}

impl Page {
    fn new(scroll: usize, total: usize, box_h: f32, row_h: f32) -> Self {
        let inner_h = (box_h - LIST_PAD_Y * 2.0).max(0.0);
        let capacity = if inner_h >= row_h {
            ((inner_h + ROW_GAP) / (row_h + ROW_GAP)).floor() as usize
        } else {
            0
        };
        let start = clamp_surface_scroll(scroll, total, capacity);
        Self {
            start,
            end: (start + capacity).min(total),
            total,
            capacity,
        }
    }

    /// The count, or which rows of it show when they don't all fit.
    fn label(&self) -> String {
        if self.total > self.capacity && self.capacity > 0 {
            format!("{}-{}/{}", self.start + 1, self.end, self.total)
        } else {
            self.total.to_string()
        }
    }
}

/// A row being filled from both ends: what is left between `left` and `right` is the title's.
struct Row {
    rect: [f32; 4],
    left: f32,
    right: f32,
    tag_h: f32,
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

/// Height of a list region that shows `count` rows without scrolling.
fn box_height(count: usize, row_h: f32) -> f32 {
    let count = count as f32;
    count * row_h + (count - 1.0).max(0.0) * ROW_GAP + LIST_PAD_Y * 2.0
}

/// Each entry with its row's rect, top to bottom inside `list`.
fn rows<T>(list: [f32; 4], row_h: f32, entries: &[T]) -> impl Iterator<Item = ([f32; 4], &T)> {
    let w = list[2].max(0.0);
    let mut y = list[1] + LIST_PAD_Y;
    entries.iter().map(move |entry| {
        let rect = [list[0], y, w, row_h];
        y += row_h + ROW_GAP;
        (rect, entry)
    })
}

/// How many groups there are, or which of them are in view when some aren't.
fn groups_label(entries: &[DockHiddenTerminalEntry], page: &Page) -> String {
    let groups =
        |rows: &[DockHiddenTerminalEntry]| rows.iter().filter(|e| e.group.is_some()).count();
    let total = groups(entries);
    let first = groups(&entries[..=page.start]);
    let last = groups(&entries[..page.end]);
    if first <= 1 && last == total {
        total.to_string()
    } else {
        format!("{first}-{last}/{total}")
    }
}

/// `path` in at most `max_cols` display columns: whole, or its last folders behind a `…`.
/// `None` when not even the last folder fits.
fn shorten_path(path: &str, max_cols: usize) -> Option<String> {
    let fits = |text: &str| !text.is_empty() && display_width(text) <= max_cols;
    if fits(path) {
        return Some(path.to_owned());
    }
    path.match_indices('/')
        .map(|(at, _)| format!("…{}", &path[at..]))
        .find(|tail| fits(tail))
}

/// How much of a kill's confirm time is left, `0.0` when it isn't armed.
fn armed_progress(progress: f32) -> f32 {
    if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

impl Painter<'_> {
    /// Both lists in what is left above the footer.
    pub fn lists(&mut self) -> DockListCapacities {
        if self.y + 1.0 < self.max_y && self.w >= 16.0 {
            self.divider();
            self.y += 1.0 + SECTION_GAP;
        }
        if self.y + self.caption_h + 16.0 > self.max_y || self.w < 24.0 {
            return DockListCapacities::default();
        }
        let (windows_h, groups_h) = self.list_heights();
        DockListCapacities {
            open_surfaces: self.window_list(windows_h),
            hidden_terminals: groups_h.map_or(0, |h| self.group_list(h)),
            live_apps: 0,
        }
    }

    /// Heights of the two list boxes. The groups take what the windows leave when both fit, and
    /// at most 62% or the spare room when they don't. `None` without groups or room for them.
    fn list_heights(&self) -> (f32, Option<f32>) {
        let model = self.model;
        let heading_h = self.caption_h + 4.0;
        let groups_chrome_h = 13.0 + self.caption_h + 4.0;
        let min_windows = box_height(1, WINDOW_ROW_H);
        let min_groups = box_height(1, GROUP_ROW_H);
        let avail = (self.max_y - self.y).max(0.0);
        if model.hidden_terminals.is_empty()
            || avail < heading_h + min_windows + groups_chrome_h + min_groups
        {
            return ((avail - heading_h).max(0.0), None);
        }

        let budget = (avail - heading_h - groups_chrome_h).max(0.0);
        let windows = box_height(model.surfaces.len().max(1), WINDOW_ROW_H);
        let groups = box_height(model.hidden_terminals.len(), GROUP_ROW_H);
        let max_groups = (budget - min_windows).max(min_groups);
        let spare = budget - windows.max(min_windows);
        let wanted = if windows + groups <= budget {
            spare
        } else {
            let share = (budget * 0.62).max(min_groups);
            groups.min(share.max(spare.max(min_groups)))
        };
        let groups_h = wanted.clamp(min_groups, max_groups);
        ((budget - groups_h).max(min_windows), Some(groups_h))
    }

    fn window_list(&mut self, h: f32) -> usize {
        let model = self.model;
        let page = Page::new(model.surface_scroll, model.surfaces.len(), h, WINDOW_ROW_H);
        self.heading("OTHER WINDOWS", &page.label());
        self.y += self.caption_h + 4.0;
        if let Some(list) = self.list_region(h, "dock:surface_list") {
            if page.total == 0 && list[2] > 16.0 && list[3] > self.small_px + 4.0 {
                let style = self.title_style(self.theme.text_muted.with_alpha(0.75), 0.2);
                let pos = [list[0] + 4.0, list[1] + 6.0];
                self.text("No other windows", pos, (list[2] - 8.0).max(0.0), style);
            }
            let shown = &model.surfaces[page.start..page.end];
            for (rect, entry) in rows(list, WINDOW_ROW_H, shown) {
                self.window_row(rect, entry);
            }
        }
        self.y += h;
        page.capacity
    }

    fn group_list(&mut self, h: f32) -> usize {
        let model = self.model;
        let total = model.hidden_terminals.len();
        let page = Page::new(model.hidden_scroll, total, h, GROUP_ROW_H);
        self.y += 6.0;
        self.divider();
        self.y += 7.0;
        self.heading("GROUPS", &groups_label(&model.hidden_terminals, &page));
        self.y += self.caption_h + 4.0;
        if let Some(list) = self.list_region(h, "dock:hidden_list") {
            let shown = &model.hidden_terminals[page.start..page.end];
            for (rect, entry) in rows(list, GROUP_ROW_H, shown) {
                self.group_row(rect, entry);
            }
        }
        page.capacity
    }

    /// Open, borderless scroll region on the dock canvas (registers the wheel-scroll hit box).
    fn list_region(&mut self, h: f32, id: &str) -> Option<[f32; 4]> {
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
            (
                t.border_urgent.with_alpha(0.18),
                t.border_urgent.with_alpha(0.85),
                1.0,
            )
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
        self.hit(format!("dock:win:{}", entry.window_id), r);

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

    fn close_button(&mut self, row: &mut Row, entry: &DockSurfaceEntry) {
        let t = self.theme;
        let button = EndButton {
            id: format!("dock:close:{}", entry.window_id),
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
                return self.status_tag(row, label, *color, 56.0, 40.0);
            }
        }
        if !entry.on_active_workspace && !entry.workspace_name.is_empty() {
            let ink = Ink {
                fill: self.theme.bg_raised.with_alpha(0.55),
                border: Color([0.0; 4]),
                text: self.theme.text_muted,
            };
            let label = format!("@{}", entry.workspace_name);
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
        let label_w = approx_text_width(label, self.caption_px);
        let w = (label_w + 8.0).clamp(24.0, 44.0);
        if let Some(r) = self.tag_box(row, row.left, w, ink) {
            let x = r[0] + ((r[2] - label_w).max(0.0) * 0.5).min(4.0);
            let style = self.tag_style(ink.text);
            self.text_in(label.as_str(), x, r, (r[2] - 4.0).max(0.0), style);
        }
        row.left += w + 5.0;
    }

    fn window_title(&mut self, row: &Row, entry: &DockSurfaceEntry, armed: bool) {
        let w = (row.right - row.left).max(0.0);
        if w <= 6.0 {
            return;
        }
        let name = if entry.title.trim().is_empty() {
            format!("Window #{}", entry.window_id)
        } else {
            entry.title.clone()
        };
        let title = if entry.floating {
            format!("[F] {name}")
        } else if entry.inactive_tab {
            format!("[T] {name}")
        } else {
            name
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
    fn group_row(&mut self, rect: [f32; 4], entry: &DockHiddenTerminalEntry) {
        let t = self.theme;
        let armed = armed_progress(entry.kill_armed_progress);
        let header = entry.group.is_some();
        let window = entry.window.as_ref();
        let row_rect = if header {
            rect
        } else {
            let indent = CHILD_INDENT.min((rect[2] * 0.15).max(0.0));
            [
                rect[0] + indent,
                rect[1],
                (rect[2] - indent).max(0.0),
                rect[3],
            ]
        };
        let no_border = Color([0.0; 4]);
        let look = if armed > 0.0 {
            (Color([0.95, 0.22, 0.12, 0.24]), HAZARD, 1.25)
        } else if header {
            (t.bg_panel.with_alpha(0.72), no_border, 0.0)
        } else if window.is_some_and(|w| w.urgent) {
            (
                t.border_urgent.with_alpha(0.18),
                t.border_urgent.with_alpha(0.85),
                1.0,
            )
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
        let action = if header { "group" } else { "attach" };
        self.hit(format!("dock:{action}:{}", entry.termd_id), r);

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
        let new = entry.new.then(|| ("new".to_owned(), t.accent.0));
        if let Some((label, color)) = entry.status_badge.as_ref().or(new.as_ref()) {
            if !label.trim().is_empty() {
                self.status_tag(&mut row, label, *color, 52.0, 36.0);
            }
        } else if let Some(w) = window {
            self.window_tag(&mut row, w);
        }
        self.group_title(&row, entry, armed > 0.0);
    }

    /// Kills a terminal or stops a whole group: the first click arms it, the second does it.
    fn kill_button(&mut self, row: &mut Row, entry: &DockHiddenTerminalEntry, armed: bool) {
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
        let action = if header { "stop_group" } else { "kill_hidden" };
        let button = EndButton {
            id: format!("dock:{action}:{}", entry.termd_id),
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
            id: format!("dock:spawn_group:{}", entry.termd_id),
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
    fn group_title(&mut self, row: &Row, entry: &DockHiddenTerminalEntry, armed: bool) {
        let mut w = (row.right - row.left).max(0.0);
        if w <= 6.0 {
            return;
        }
        let t = self.theme;
        let subtitle = entry.subtitle.trim();
        if let Some(folded) = entry.group {
            let chevron = if folded { "▶" } else { "▼" };
            let chev_w = approx_text_width("▼ ", self.caption_px);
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
                } else {
                    t.text_primary.with_alpha(0.92)
                },
                0.22,
            );
            if !subtitle.is_empty() {
                let sub_w = approx_text_width(subtitle, self.caption_px);
                let name_w = approx_text_width(&entry.title, self.small_px);
                let sub_style = self.tag_style(t.text_muted.with_alpha(0.68));
                if name_w + 8.0 + sub_w <= name_avail {
                    self.text_in(&entry.title, name_x, row.rect, name_w + 2.0, name_style);
                    self.text_in(
                        subtitle,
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
                        subtitle,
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

        let title = if entry.title.trim().is_empty() {
            entry.termd_id.clone()
        } else {
            entry.title.clone()
        };
        let title = match entry.window.as_ref() {
            Some(w) if w.floating => format!("[F] {title}"),
            Some(w) if w.inactive_tab => format!("[T] {title}"),
            _ => title,
        };
        let room = w - approx_text_width(&title, self.small_px) - 10.0;
        let max_cols = (room / approx_text_width("0", self.caption_px)).max(0.0) as usize;
        if let Some(path) = shorten_path(subtitle, max_cols) {
            let path_w = approx_text_width(&path, self.caption_px);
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
    fn row_box(
        &mut self,
        rect: [f32; 4],
        (fill, border, border_width): (Color, Color, f32),
        armed: f32,
    ) -> Option<[f32; 4]> {
        let r = if fill.0[3] > 0.0 || (border_width > 0.0 && border.0[3] > 0.0) {
            let style = BoxStyle {
                fill,
                border,
                border_width,
                radius: self.theme.radius_sm,
                z: 0.1,
            };
            self.boxed(rect, style)?
        } else {
            clip_to_bounds(rect, self.bounds)?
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
        let r = if button.ink.fill.0[3] > 0.0
            || (button.border_width > 0.0 && button.ink.border.0[3] > 0.0)
        {
            let style = BoxStyle {
                fill: button.ink.fill,
                border: button.ink.border,
                border_width: button.border_width,
                radius: 3.0,
                z: 0.16,
            };
            self.boxed([x, y, w, h], style)
        } else {
            clip_to_bounds([x, y, w, h], self.bounds)
        };
        if let Some(r) = r {
            let px = button.max_px.min(r[3] * 0.72).max(8.0);
            let spare = (r[2] - approx_text_width(button.label, px)).max(0.0);
            let style = TextStyle {
                px,
                color: button.ink.text,
                z: 0.25,
            };
            self.text_in(button.label, r[0] + spare * 0.5, r, r[2], style);
            self.hit(button.id, r);
        }
        row.right = x - 4.0;
    }

    fn status_tag(&mut self, row: &mut Row, label: &str, color: [f32; 4], max_w: f32, room: f32) {
        let color = Color(clean_color(color));
        let ink = Ink {
            fill: color.with_alpha(0.16),
            border: Color([0.0; 4]),
            text: color.with_alpha(0.95),
        };
        self.tag(row, label.trim(), (22.0, max_w), room, ink);
    }

    /// A tag at the right of `row`, when that leaves the title more than `room`.
    fn tag(&mut self, row: &mut Row, label: &str, limits: (f32, f32), room: f32, ink: Ink) {
        let w = (approx_text_width(label, self.caption_px) + 8.0).clamp(limits.0, limits.1);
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

    fn tag_style(&self, color: Color) -> TextStyle {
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
        // "~/漢語/app" has 8 scalars but 10 display columns (2 wide CJK chars).
        assert_eq!(
            shorten_path("~/漢語/app", 10).as_deref(),
            Some("~/漢語/app")
        );
        assert_eq!(shorten_path("~/漢語/app", 8).as_deref(), Some("…/app"));
        // "~/👨‍👩‍👧/a" has 9 scalars but only 6 display columns.
        assert_eq!(shorten_path("~/👨‍👩‍👧/a", 6).as_deref(), Some("~/👨‍👩‍👧/a"));
        assert_eq!(shorten_path("~/👨‍👩‍👧/a", 5).as_deref(), Some("…/a"));
    }
}
