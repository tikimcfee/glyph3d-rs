//! The dock's quiet rows ([`DockRowStyle`] `compact`, `two-line` and `adaptive`).
//!
//! A quiet row has no box. It is filled only while it is hovered, selected, urgent or its kill
//! is armed; it has a rail only for a state worth seeing (running, waiting, error) or when it
//! is selected; its close or kill button is drawn only while it is hovered or selected. It
//! says its agent's state in a word, never in a pill.
//!
//! Every row of one depth shares one title edge, the edge the classic rows have: a group's
//! chevron under its machine's name, a terminal's title under its group's name. The fill and
//! the rail start one gutter left of the title, and a compact row's state dot stands in that
//! gutter, so a two-line row and a compact row of one list line up whichever the style.

use std::borrow::Cow;

use super::lists::{
    armed_progress, clean_scroll_offset, is_hidden_only_group, shorten_path, status_word, Row,
    DEPTH_STEP, HAZARD, HAZARD_BAR, LIST_PAD_Y, URGENT_TINT,
};
use super::painter::{BoxStyle, Painter, TextStyle};
use super::{
    DockAgentState, DockHiddenTerminalEntry, DockRowStyle, DockSurfaceEntry, DockViewportBounds,
};
use crate::draw::{clean_color, join_prefix_str, join_prefix_u64};
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::theme::Color;

/// A one-line row: a plain terminal, a window.
const COMPACT_H: f32 = 26.0;
/// A two-line row: its title, and its meta line under it.
const TWO_LINE_H: f32 = 40.0;
/// Where a two-line row's title and meta lines start, from its top.
const TITLE_Y: f32 = 6.0;
const META_Y: f32 = 23.5;
const MACHINE_H: f32 = 26.0;
const GROUP_H: f32 = 24.0;
/// Between two rows, so two fills never touch.
const ROW_GAP: f32 = 2.0;
/// Above a machine's header after the first: a hairline in the middle of it.
const SECTION_GAP: f32 = 9.0;
/// From where a row's fill and rail start to its title.
const GUTTER: f32 = 16.0;
/// The column at a row's right end its close or kill button appears in. Always kept free, so
/// a title is not cut again when the pointer comes over its row.
const BUTTON_COL: f32 = 20.0;
/// How much of the text colour a hovered row is tinted with, and how much of `bg_selected` a
/// selected one is filled with. The HUD blends in linear light: 3% of a light colour over a
/// dark panel is already a visible step.
const HOVER_TINT: f32 = 0.022;
const SELECTED_ALPHA: f32 = 0.70;
/// A quiet row is taller than a classic one, and a tint over more pixels weighs more: an
/// urgent quiet row gets three quarters of the classic row's.
const QUIET_URGENT_TINT: f32 = URGENT_TINT * 0.75;

/// Why a row is filled.
#[derive(Clone, Copy)]
struct Look {
    armed: f32,
    urgent: bool,
    selected: bool,
    hovered: bool,
}

/// A row's geometry: the whole row (what a click hits), where its fill starts, where its
/// title starts, and where its text ends.
#[derive(Clone, Copy)]
struct Quiet {
    rect: [f32; 4],
    fill_x: f32,
    edge: f32,
    right: f32,
}

impl Quiet {
    /// A row `depth` levels in: its title starts under the name of the row above it.
    fn new(rect: [f32; 4], depth: f32) -> Self {
        let edge = (rect[0] + 6.0 + DEPTH_STEP * depth).min(rect[0] + rect[2]);
        Self {
            rect,
            fill_x: (edge - GUTTER).max(rect[0]),
            edge,
            right: rect[0] + rect[2] - 4.0,
        }
    }

    fn body(&self) -> [f32; 4] {
        let [_, y, _, h] = self.rect;
        [
            self.fill_x,
            y,
            (self.rect[0] + self.rect[2] - self.fill_x).max(0.0),
            h,
        ]
    }
}

/// What a one-line row says at its right end.
enum Caption<'a> {
    /// A word that is always shown: a busy agent's state.
    Kept(&'a str, Color),
    /// The first of these that fits beside the whole title (an empty one is skipped).
    Spare([&'a str; 2], Color),
    /// As much of a path as fits beside the whole title.
    Path(&'a str),
}

/// One word of a two-line row's meta line.
struct Word<'a> {
    text: Cow<'a, str>,
    color: Color,
}

impl Painter<'_> {
    /// Whether the lists are drawn with quiet rows.
    pub(super) fn quiet(&self) -> bool {
        self.model.row_style != DockRowStyle::Classic
    }

    /// Whether the pointer is on the hit box `<prefix><key>`.
    fn hovers(&self, prefix: &str, key: &str) -> bool {
        self.model
            .hovered
            .as_deref()
            .is_some_and(|id| id.strip_prefix(prefix) == Some(key))
    }

    /// Whether the pointer is on a window's row or its close button.
    fn hovers_window(&self, window_id: u64) -> bool {
        let Some(id) = self.model.hovered.as_deref() else {
            return false;
        };
        ["dock:win:", "dock:close:"].iter().any(|prefix| {
            id.strip_prefix(prefix)
                .and_then(|rest| rest.parse::<u64>().ok())
                == Some(window_id)
        })
    }

    /// A quiet header's fill: none, or the hover tint while the pointer is on it or one of
    /// its buttons (`prefixes` of their hit ids).
    pub(super) fn quiet_header_fill(&self, prefixes: &[&str], key: &str) -> Color {
        if prefixes.iter().any(|prefix| self.hovers(prefix, key)) {
            self.theme.text_primary.with_alpha(HOVER_TINT)
        } else {
            Color([0.0; 4])
        }
    }

    /// Whether a terminal's row is the two-line one.
    fn two_line(&self, entry: &DockHiddenTerminalEntry) -> bool {
        match self.model.row_style {
            DockRowStyle::TwoLine => true,
            DockRowStyle::Adaptive => entry.agent.is_some(),
            DockRowStyle::Classic | DockRowStyle::Compact => false,
        }
    }

    /// `(space above, height)` of the `GROUPS` entry `idx`.
    fn quiet_entry_height(&self, idx: usize) -> (f32, f32) {
        let entry = &self.model.hidden_terminals[idx];
        if entry.machine.is_some() {
            (if idx > 0 { SECTION_GAP } else { 0.0 }, MACHINE_H)
        } else if entry.group.is_some() {
            (0.0, GROUP_H)
        } else if self.two_line(entry) {
            (0.0, TWO_LINE_H)
        } else {
            (0.0, COMPACT_H)
        }
    }

    /// The least a list is given: one compact row.
    pub(super) fn quiet_min_list_height(&self) -> f32 {
        COMPACT_H + LIST_PAD_Y * 2.0
    }

    /// Content height of `OTHER WINDOWS`.
    pub(super) fn quiet_windows_height(&self) -> f32 {
        let n = self.model.surfaces.len().max(1) as f32;
        n * COMPACT_H + (n - 1.0) * ROW_GAP + LIST_PAD_Y * 2.0
    }

    /// Content height of `GROUPS`.
    pub(super) fn quiet_groups_height(&self) -> f32 {
        let n = self.model.hidden_terminals.len();
        if n == 0 {
            return 0.0;
        }
        let rows: f32 = (0..n)
            .map(|idx| {
                let (above, h) = self.quiet_entry_height(idx);
                above + h
            })
            .sum();
        rows + (n - 1) as f32 * ROW_GAP + LIST_PAD_Y * 2.0
    }

    /// `OTHER WINDOWS` as quiet one-line rows (its heading is already drawn).
    pub(super) fn quiet_window_list(&mut self, h: f32) -> DockViewportBounds {
        let model = self.model;
        let total = model.surfaces.len();
        let content_height = if total == 0 {
            0.0
        } else {
            self.quiet_windows_height()
        };
        let mut viewport_height = 0.0;
        if let Some(vp) = self.list_region(h, "dock:surface_list") {
            viewport_height = vp[3];
            let max_scroll = (content_height - vp[3]).max(0.0);
            let scroll = clean_scroll_offset(model.surface_scroll_px, max_scroll);
            let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
            let row_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);
            self.begin_clip(vp, total.min((vp[3] / COMPACT_H) as usize + 2));
            let mut y = LIST_PAD_Y;
            for entry in &model.surfaces {
                if y + COMPACT_H >= scroll - 2.0 && y <= scroll + vp[3] + 2.0 {
                    self.quiet_window_row([vp[0], vp[1] + y - scroll, row_w, COMPACT_H], entry);
                }
                y += COMPACT_H + ROW_GAP;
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

    /// `GROUPS` as quiet rows (its heading is already drawn): rows of three heights, a
    /// hairline above each machine after the first.
    pub(super) fn quiet_group_list(&mut self, h: f32) -> DockViewportBounds {
        let model = self.model;
        let total = model.hidden_terminals.len();
        let content_height = self.quiet_groups_height();
        let mut viewport_height = 0.0;
        if let Some(vp) = self.list_region(h, "dock:hidden_list") {
            viewport_height = vp[3];
            let max_scroll = (content_height - vp[3]).max(0.0);
            let scroll = clean_scroll_offset(model.hidden_scroll_px, max_scroll);
            let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
            let row_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);
            self.begin_clip(vp, total.min((vp[3] / GROUP_H) as usize + 2));
            let mut y = LIST_PAD_Y;
            for idx in 0..total {
                let (above, row_h) = self.quiet_entry_height(idx);
                let top = y + above;
                y = top + row_h + ROW_GAP;
                if top + row_h < scroll - 2.0 - above || top > scroll + vp[3] + 2.0 {
                    continue;
                }
                let rect = [vp[0], vp[1] + top - scroll, row_w, row_h];
                let entry = &model.hidden_terminals[idx];
                if entry.machine.is_some() {
                    if above > 0.0 {
                        let line_y = (rect[1] - (above + ROW_GAP) * 0.5).floor();
                        let fill = self.theme.border_subtle.with_alpha(0.32);
                        self.boxed(
                            [rect[0], line_y, rect[2], 1.0],
                            BoxStyle::flat(fill, 0.0, 0.08),
                        );
                    }
                    self.machine_row(rect, entry);
                } else if entry.group.is_some() {
                    let hidden_only = is_hidden_only_group(&model.hidden_terminals, idx, entry);
                    self.group_row(rect, entry, hidden_only);
                } else {
                    self.quiet_terminal_row(rect, entry);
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

    /// A row's fill, when it has a reason for one, and its rail in `rail`'s colour.
    fn quiet_ground(&mut self, row: Quiet, look: Look, rail: Option<Color>) {
        let t = self.theme;
        let none = Color([0.0; 4]);
        let style = if look.armed > 0.0 {
            (Color([0.95, 0.22, 0.12, 0.24]), HAZARD, 1.25)
        } else if look.urgent {
            (t.border_urgent.with_alpha(QUIET_URGENT_TINT), none, 0.0)
        } else if look.selected {
            (t.bg_selected.with_alpha(SELECTED_ALPHA), none, 0.0)
        } else if look.hovered {
            (t.text_primary.with_alpha(HOVER_TINT), none, 0.0)
        } else {
            (none, none, 0.0)
        };
        let _ = self.row_box(row.body(), style, look.armed);
        if let Some(color) = rail {
            self.side_bar(row.body(), (0.0, 5.0), color);
        }
    }

    /// The rail of a row in `look` whose agent is in `state`: the warning's, the urgent
    /// colour, the accent of the selected row, else the state's while it is worth seeing.
    fn quiet_rail(&self, look: Look, state: Option<DockAgentState>) -> Option<Color> {
        let t = self.theme;
        if look.armed > 0.0 {
            Some(HAZARD_BAR)
        } else if look.urgent {
            Some(t.border_urgent)
        } else if look.selected {
            Some(t.accent)
        } else {
            state.filter(|s| s.is_busy()).map(|s| s.color(t))
        }
    }

    /// A terminal's quiet row: two lines or one, as the style has it.
    fn quiet_terminal_row(&mut self, rect: [f32; 4], entry: &DockHiddenTerminalEntry) {
        let t = self.theme;
        let Some(r) = self.clip_rect(rect) else {
            return;
        };
        self.hit(join_prefix_str("dock:attach:", &entry.termd_id), r);

        let window = entry.window.as_ref();
        let look = Look {
            armed: armed_progress(entry.kill_armed_progress),
            urgent: window.is_some_and(|w| w.urgent),
            selected: window.is_some_and(|w| w.focused),
            hovered: self.hovers("dock:attach:", &entry.termd_id)
                || self.hovers("dock:kill_hidden:", &entry.termd_id)
                || window.is_some_and(|w| self.hovers_window(w.window_id)),
        };
        let state = entry.agent.as_ref().map(|a| a.state);
        let row = Quiet::new(r, if entry.indented { 2.0 } else { 1.0 });
        let rail = self.quiet_rail(look, state);
        self.quiet_ground(row, look, rail);

        let two_line = self.two_line(entry);
        let title_line = if two_line {
            [r[0], r[1], r[2], COMPACT_H]
        } else {
            r
        };
        let has_button = look.hovered || look.selected || look.armed > 0.0;
        if has_button {
            let mut buttons = Row {
                rect: title_line,
                left: row.edge,
                right: row.right,
                tag_h: 14.0,
            };
            match (window, look.armed > 0.0) {
                (Some(w), false) => self.close_button(&mut buttons, w),
                (_, armed) => self.kill_button(&mut buttons, entry, armed),
            }
        }

        let raw_title = if entry.title.trim().is_empty() {
            entry.termd_id.as_str()
        } else {
            entry.title.as_str()
        };
        let title: Cow<'_, str> = match window {
            Some(w) if w.floating => join_prefix_str("[F] ", raw_title).into(),
            Some(w) if w.inactive_tab => join_prefix_str("[T] ", raw_title).into(),
            _ => raw_title.into(),
        };
        let title_color = if look.selected || look.armed > 0.0 {
            t.text_primary
        } else if entry.open {
            t.text_primary.with_alpha(0.88)
        } else {
            t.text_muted.with_alpha(0.88)
        };
        let elsewhere = window
            .filter(|w| !w.on_active_workspace && !w.workspace_name.is_empty())
            .map(|w| join_prefix_str("@", &w.workspace_name));

        if two_line {
            let style = TextStyle {
                px: self.body_px,
                color: title_color,
                z: 0.22,
            };
            let room = (row.right - BUTTON_COL - row.edge).max(0.0);
            self.text(title, [row.edge, r[1] + TITLE_Y], room, style);

            // The meta line: what it is doing, in what, where.
            let mut lead = Vec::with_capacity(3);
            if let Some(state) = state {
                lead.push(Word {
                    text: state.word().into(),
                    color: state.color(t),
                });
            } else if !entry.open {
                lead.push(Word {
                    text: "hidden".into(),
                    color: t.text_muted.with_alpha(0.70),
                });
            }
            if entry.new {
                lead.push(Word {
                    text: "new".into(),
                    color: t.accent,
                });
            }
            let harness = entry
                .agent
                .as_ref()
                .map(|a| a.harness.trim())
                .filter(|h| !h.is_empty());
            self.quiet_meta(
                row,
                r[1] + META_Y,
                lead,
                harness,
                elsewhere,
                &entry.subtitle,
            );
        } else {
            // The state dot, in the gutter: the state's colour, a quieter one for a terminal
            // that is nobody's agent, a ring for one without a window.
            let dot = 6.0;
            let dot_rect = [row.edge - 10.0, r[1] + (r[3] - dot) * 0.5, dot, dot];
            let (fill, ring) = match state {
                Some(state) if state.is_busy() => (state.color(t), 0.0),
                Some(_) => (t.text_muted.with_alpha(0.55), 0.0),
                None if entry.open => (t.text_muted.with_alpha(0.20), 0.0),
                None => (Color([0.0; 4]), 1.0),
            };
            self.boxed(
                dot_rect,
                BoxStyle {
                    fill,
                    border: t.text_muted.with_alpha(0.55),
                    border_width: ring,
                    radius: dot * 0.5,
                    z: 0.18,
                },
            );

            // At the right: the state while it is busy, else where the row is or lives.
            let muted = t.text_muted.with_alpha(0.80);
            let caption = match state {
                Some(state) if state.is_busy() => Caption::Kept(state.word(), state.color(t)),
                _ if entry.new => Caption::Kept("new", t.accent),
                _ => match &elsewhere {
                    Some(ws) => Caption::Spare([ws.as_str(), ""], muted),
                    None => Caption::Path(entry.subtitle.trim()),
                },
            };
            self.quiet_line(row, has_button, title, title_color, caption);
        }
    }

    /// A window's quiet row in `OTHER WINDOWS`: its title, and at the right its status, or
    /// what it is and the workspace it is on when that is not the active one.
    fn quiet_window_row(&mut self, rect: [f32; 4], entry: &DockSurfaceEntry) {
        let t = self.theme;
        let Some(r) = self.clip_rect(rect) else {
            return;
        };
        self.hit(join_prefix_u64("dock:win:", entry.window_id), r);
        let look = Look {
            armed: armed_progress(entry.kill_armed_progress),
            urgent: entry.urgent,
            selected: entry.focused,
            hovered: self.hovers_window(entry.window_id),
        };
        let row = Quiet::new(r, 1.0);
        let rail = self.quiet_rail(look, None);
        self.quiet_ground(row, look, rail);
        let has_button = look.hovered || look.selected || look.armed > 0.0;
        if has_button {
            let mut buttons = Row {
                rect: r,
                left: row.edge,
                right: row.right,
                tag_h: 14.0,
            };
            self.close_button(&mut buttons, entry);
        }

        let prefix = if entry.floating {
            "[F] "
        } else if entry.inactive_tab {
            "[T] "
        } else {
            ""
        };
        let title: Cow<'_, str> = if entry.title.trim().is_empty() {
            format!("{prefix}Window #{}", entry.window_id).into()
        } else if prefix.is_empty() {
            entry.title.as_str().into()
        } else {
            join_prefix_str(prefix, &entry.title).into()
        };
        let title_color = if look.selected || look.armed > 0.0 {
            t.text_primary
        } else if entry.on_active_workspace {
            t.text_primary.with_alpha(0.88)
        } else {
            t.text_muted
        };
        let status = entry
            .status_badge
            .as_ref()
            .map(|(label, color)| (status_word(label).to_ascii_lowercase(), *color))
            .filter(|(label, _)| !label.is_empty());
        let kind = entry.kind_badge.trim().to_ascii_lowercase();
        let elsewhere = (!entry.on_active_workspace && !entry.workspace_name.is_empty())
            .then(|| join_prefix_str("@", &entry.workspace_name));
        let both = elsewhere
            .as_ref()
            .filter(|_| !kind.is_empty())
            .map(|ws| format!("{kind} · {ws}"));
        let muted = t.text_muted.with_alpha(0.80);
        let caption = match (&status, &elsewhere) {
            (Some((label, color)), _) => Caption::Spare(
                [label.as_str(), ""],
                Color(clean_color(*color)).with_alpha(0.95),
            ),
            // What it is and where; where alone when both do not fit beside the title.
            (None, Some(ws)) => Caption::Spare([both.as_deref().unwrap_or(ws), ws], muted),
            (None, None) => Caption::Spare([kind.as_str(), ""], muted),
        };
        self.quiet_line(row, has_button, title, title_color, caption);
    }

    /// One line: `title` at the row's edge and `caption` right-aligned at the row's end, or
    /// before the button when the row shows one. The title's room does not depend on the
    /// button, so it is not cut again when the pointer comes over the row.
    fn quiet_line(
        &mut self,
        row: Quiet,
        has_button: bool,
        title: Cow<'_, str>,
        title_color: Color,
        caption: Caption<'_>,
    ) {
        let t = self.theme;
        let px = self.caption_px;
        let right = row.right - if has_button { BUTTON_COL } else { 0.0 };
        let mut room = (row.right - BUTTON_COL - row.edge).max(0.0);
        let title_w = self.theme.text_width(&title, self.body_px);
        // What is left of the title's room once the title is whole.
        let spare = room - title_w - 8.0;
        let shown: Option<(Cow<'_, str>, Color)> = match caption {
            Caption::Kept(word, color) => Some((word.into(), color)),
            Caption::Spare(candidates, color) => candidates
                .into_iter()
                .find(|c| !c.is_empty() && self.theme.text_width(c, px) <= spare)
                .map(|c| (c.into(), color)),
            Caption::Path(path) => shorten_path(path, self.theme.cols_in(spare, px))
                .map(|(path, _)| (path.into(), t.text_muted.with_alpha(0.68))),
        };
        if let Some((text, color)) = shown {
            let w = self.theme.text_width(&text, px);
            if w + 24.0 < room {
                let style = TextStyle { px, color, z: 0.22 };
                self.text_in(text, right - w, row.rect, w, style);
                room -= w + 8.0;
            }
        }
        let style = TextStyle {
            px: self.body_px,
            color: title_color,
            z: 0.22,
        };
        self.text_in(title, row.edge, row.rect, room.max(0.0), style);
    }

    /// A two-line row's meta line at `y`: `lead` (the state, never dropped), then the harness,
    /// the workspace the window is on when it is not the active one, and the cwd. When the
    /// line is short of room the cwd is shortened from the left, then dropped, then the
    /// harness, then the workspace.
    fn quiet_meta(
        &mut self,
        row: Quiet,
        y: f32,
        lead: Vec<Word<'_>>,
        harness: Option<&str>,
        elsewhere: Option<String>,
        path: &str,
    ) {
        const SEP: &str = " · ";
        let t = self.theme;
        let px = self.caption_px;
        let quiet = t.text_muted.with_alpha(0.82);
        let budget = self.theme.cols_in(row.right - row.edge, px);
        let cols = |s: &str| crate::display_width::display_width(s);
        let joined = |words: &[Word<'_>]| -> usize {
            words.iter().map(|w| cols(&w.text)).sum::<usize>()
                + words.len().saturating_sub(1) * cols(SEP)
        };

        let mut words = lead;
        let mut optional: Vec<Word<'_>> = Vec::with_capacity(2);
        if let Some(harness) = harness {
            optional.push(Word {
                text: harness.into(),
                color: quiet,
            });
        }
        if let Some(ws) = elsewhere {
            optional.push(Word {
                text: ws.into(),
                color: t.text_muted.with_alpha(0.86),
            });
        }
        // The harness goes before the workspace: drop from the front of what is optional.
        while !optional.is_empty() && {
            let all =
                joined(&words) + joined(&optional) + cols(SEP) * usize::from(!words.is_empty());
            all > budget
        } {
            optional.remove(0);
        }
        words.extend(optional);

        let used = joined(&words);
        let sep = if words.is_empty() { 0 } else { cols(SEP) };
        if let Some((path, _)) = shorten_path(path.trim(), budget.saturating_sub(used + sep)) {
            words.push(Word {
                text: path.into(),
                color: t.text_muted.with_alpha(0.74),
            });
        }

        let mut x = row.edge;
        let last = words.len().saturating_sub(1);
        for (i, word) in words.into_iter().enumerate() {
            let w = self.theme.text_width(&word.text, px);
            let style = TextStyle {
                px,
                color: word.color,
                z: 0.22,
            };
            self.text(word.text, [x, y], (row.right - x).max(0.0), style);
            x += w;
            if i < last {
                let style = TextStyle {
                    px,
                    color: t.text_muted.with_alpha(0.40),
                    z: 0.22,
                };
                self.text(SEP, [x, y], (row.right - x).max(0.0), style);
                x += self.theme.text_width(SEP, px);
            }
        }
    }
}
