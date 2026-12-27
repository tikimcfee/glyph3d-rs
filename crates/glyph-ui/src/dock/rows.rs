//! The dock's modern row styles ([`DockRowStyle`] `cards`, `two-line`, `adaptive`, `compact`).
//!
//! - `Cards` draws each row as a raised 48 px card with a subtle 1 px border, a 26×26
//!   state-tinted kind tile on the left, a two-line text stack with an inline tinted status chip,
//!   hover brightening + hover-revealed `×` in reserved `BUTTON_COL`, and no left rail or
//!   right-side status pill.
//! - The quiet styles (`compact`, `two-line`, `adaptive`) draw no box around resting rows: a fill
//!   only while hovered, selected, urgent or armed; a left rail only for a state worth seeing or
//!   the selected row; close/kill buttons only on hover or selection; and no pills.
//!
//! In quiet styles, every row of one depth shares one title edge, the edge the classic rows have:
//! a group's chevron under its machine's name, a terminal's title under its group's name. The fill
//! and the rail start one gutter left of the title, and a compact row's state dot stands in that
//! gutter, so a two-line row and a compact row of one list line up whichever the style.

use std::borrow::Cow;

use super::lists::{
    animated_list_height, armed_progress, clean_scroll_offset, is_hidden_only_group, shorten_path,
    status_word, RevealListLayout, Row, DEPTH_STEP, HAZARD, HAZARD_BAR, LIST_PAD_Y, URGENT_TINT,
};
use super::painter::{BoxStyle, Painter, TextStyle};
use super::{
    DockAgentState, DockHiddenTerminalEntry, DockRowStyle, DockSurfaceEntry, DockViewportBounds,
};
use crate::draw::{clean_color, join_prefix_str, join_prefix_u64, text_y_centered};
use crate::scroll::SCROLLBAR_GUTTER_PX;
use crate::theme::Color;

/// A one-line row: a plain terminal, a window.
const COMPACT_H: f32 = 26.0;
/// A two-line row: its title, and its meta line under it.
const TWO_LINE_H: f32 = 40.0;
/// A raised card row (`DockRowStyle::Cards`).
const CARD_H: f32 = 48.0;
/// Vertical gap between consecutive cards/headers in `Cards` mode.
const CARD_GAP: f32 = 6.0;
/// Horizontal padding inside a card's left edge before its kind tile.
const CARD_PAD_X: f32 = 8.0;
/// Width and height of a card's left state-tinted kind tile.
const CARD_TILE: f32 = 26.0;
/// Horizontal gap between a card's kind tile and its two-line text stack.
const CARD_TILE_GAP: f32 = 7.0;
/// Horizontal inner padding inside a card's inline status chip.
const CARD_CHIP_PAD_X: f32 = 5.0;
/// Horizontal gap after a card's inline status chip before muted `harness · cwd`.
const CARD_CHIP_GAP: f32 = 6.0;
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

/// Blend `tint` over `base` in sRGB (`color-mix(in srgb, tint factor, base)`), keeping `base` alpha.
fn mix_color(base: Color, tint: Color, factor: f32) -> Color {
    let f = factor.clamp(0.0, 1.0);
    let inv = 1.0 - f;
    Color([
        base.0[0] * inv + tint.0[0] * f,
        base.0[1] * inv + tint.0[1] * f,
        base.0[2] * inv + tint.0[2] * f,
        base.0[3],
    ])
}

/// Kind glyph shown centered inside a card's left 26×26 tile for an `OTHER WINDOWS` row.
fn window_kind_glyph(kind_badge: &str) -> &'static str {
    let kind = kind_badge.trim();
    if kind.eq_ignore_ascii_case("REPO") {
        // `⑂` is in no bundled font; `⎇` is in bundled DejaVu Sans (matches Omnibus Repos glyph).
        "⎇"
    } else if kind.eq_ignore_ascii_case("TERM") || kind.eq_ignore_ascii_case("RMT") {
        ">_"
    } else {
        "▣"
    }
}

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

/// Content and geometry for line 2 of a `DockRowStyle::Cards` row.
struct CardMeta<'a> {
    x_start: f32,
    x_right: f32,
    chip_y: f32,
    chip_h: f32,
    chip: Option<(&'a str, Color)>,
    lead: Vec<Word<'a>>,
    optional: Vec<Word<'a>>,
    path: &'a str,
}

impl Painter<'_> {
    /// Whether the lists are drawn with non-classic rows (`Cards`, `TwoLine`, `Adaptive`, `Compact`).
    pub(super) fn quiet(&self) -> bool {
        self.model.row_style != DockRowStyle::Classic
    }

    /// Whether the lists are drawn as raised `Cards` rows.
    fn is_cards(&self) -> bool {
        self.model.row_style == DockRowStyle::Cards
    }

    /// Vertical gap between consecutive list rows for the active non-classic style.
    fn quiet_row_gap(&self) -> f32 {
        if self.is_cards() {
            CARD_GAP
        } else {
            ROW_GAP
        }
    }

    /// Height of one `OTHER WINDOWS` row for the active non-classic style.
    fn quiet_window_row_h(&self) -> f32 {
        if self.is_cards() {
            CARD_H
        } else {
            COMPACT_H
        }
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

    /// Whether a terminal's row is the quiet two-line one.
    fn two_line(&self, entry: &DockHiddenTerminalEntry) -> bool {
        match self.model.row_style {
            DockRowStyle::TwoLine => true,
            DockRowStyle::Adaptive => entry.agent.is_some(),
            DockRowStyle::Classic | DockRowStyle::Compact | DockRowStyle::Cards => false,
        }
    }

    /// `(space above, height)` of the `GROUPS` entry `idx`.
    fn quiet_entry_height(&self, idx: usize) -> (f32, f32) {
        let entry = &self.model.hidden_terminals[idx];
        if entry.machine.is_some() {
            (if idx > 0 { SECTION_GAP } else { 0.0 }, MACHINE_H)
        } else if entry.group.is_some() {
            (0.0, GROUP_H)
        } else if self.is_cards() {
            (0.0, CARD_H)
        } else if self.two_line(entry) {
            (0.0, TWO_LINE_H)
        } else {
            (0.0, COMPACT_H)
        }
    }

    /// The least a list is given: one row in the active style.
    pub(super) fn quiet_min_list_height(&self) -> f32 {
        self.quiet_window_row_h() + LIST_PAD_Y * 2.0
    }

    /// Content height of `OTHER WINDOWS`.
    pub(super) fn quiet_windows_height(&self) -> f32 {
        let row_h = self.quiet_window_row_h();
        let gap = self.quiet_row_gap();
        animated_list_height(
            self.model.surfaces.len(),
            gap,
            |_| (0.0, row_h),
            |i| self.model.surfaces[i].reveal,
        )
    }

    /// Content height of `GROUPS`.
    pub(super) fn quiet_groups_height(&self) -> f32 {
        let gap = self.quiet_row_gap();
        animated_list_height(
            self.model.hidden_terminals.len(),
            gap,
            |idx| self.quiet_entry_height(idx),
            |idx| self.model.hidden_terminals[idx].reveal,
        )
    }

    /// `OTHER WINDOWS` as cards or quiet one-line rows (its heading is already drawn).
    pub(super) fn quiet_window_list(&mut self, h: f32) -> DockViewportBounds {
        let model = self.model;
        let total = model.surfaces.len();
        let content_height = self.quiet_windows_height();
        let row_h = self.quiet_window_row_h();
        let gap = self.quiet_row_gap();
        let cards = self.is_cards();
        let mut viewport_height = 0.0;
        if let Some(vp) = self.list_region(h, "dock:surface_list") {
            viewport_height = vp[3];
            let max_scroll = (content_height - vp[3]).max(0.0);
            let scroll = clean_scroll_offset(model.surface_scroll_px, max_scroll);
            let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
            let row_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);
            let est = total.min((vp[3] / row_h) as usize + 2);
            self.paint_reveal_list(
                RevealListLayout {
                    vp,
                    row_w,
                    scroll,
                    total,
                    gap,
                    est_visible: est,
                },
                |_| (0.0, row_h),
                |i| model.surfaces[i].reveal,
                |painter, i, rect, _| {
                    let entry = &painter.model.surfaces[i];
                    if cards {
                        painter.card_window_row(rect, entry);
                    } else {
                        painter.quiet_window_row(rect, entry);
                    }
                },
            );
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

    /// `GROUPS` as cards or quiet rows (its heading is already drawn): a hairline above each
    /// machine after the first.
    pub(super) fn quiet_group_list(&mut self, h: f32) -> DockViewportBounds {
        let model = self.model;
        let total = model.hidden_terminals.len();
        let content_height = self.quiet_groups_height();
        let gap = self.quiet_row_gap();
        let cards = self.is_cards();
        let mut viewport_height = 0.0;
        if let Some(vp) = self.list_region(h, "dock:hidden_list") {
            viewport_height = vp[3];
            let max_scroll = (content_height - vp[3]).max(0.0);
            let scroll = clean_scroll_offset(model.hidden_scroll_px, max_scroll);
            let has_sb = max_scroll > 0.5 && vp[2] > SCROLLBAR_GUTTER_PX + 40.0;
            let row_w = (vp[2] - if has_sb { SCROLLBAR_GUTTER_PX } else { 0.0 }).max(0.0);
            let est = total.min((vp[3] / GROUP_H) as usize + 2);
            let row_style = model.row_style;
            let hidden = &model.hidden_terminals;
            self.paint_reveal_list(
                RevealListLayout {
                    vp,
                    row_w,
                    scroll,
                    total,
                    gap,
                    est_visible: est,
                },
                |idx| {
                    let entry = &hidden[idx];
                    if entry.machine.is_some() {
                        (if idx > 0 { SECTION_GAP } else { 0.0 }, MACHINE_H)
                    } else if entry.group.is_some() {
                        (0.0, GROUP_H)
                    } else if row_style == DockRowStyle::Cards {
                        (0.0, CARD_H)
                    } else if matches!(row_style, DockRowStyle::TwoLine)
                        || (matches!(row_style, DockRowStyle::Adaptive) && entry.agent.is_some())
                    {
                        (0.0, TWO_LINE_H)
                    } else {
                        (0.0, COMPACT_H)
                    }
                },
                |idx| hidden[idx].reveal,
                |painter, idx, rect, above| {
                    let entry = &painter.model.hidden_terminals[idx];
                    if entry.machine.is_some() {
                        if above > 0.0 {
                            let line_y = (rect[1] - (above + gap) * 0.5).floor();
                            let fill = painter.theme.border_subtle.with_alpha(0.32);
                            painter.boxed(
                                [rect[0], line_y, rect[2], 1.0],
                                BoxStyle::flat(fill, 0.0, 0.08),
                            );
                        }
                        painter.machine_row(rect, entry);
                    } else if entry.group.is_some() {
                        let hidden_only =
                            is_hidden_only_group(&painter.model.hidden_terminals, idx, entry);
                        painter.group_row(rect, entry, hidden_only);
                    } else if cards {
                        painter.card_terminal_row(rect, entry);
                    } else {
                        painter.quiet_terminal_row(rect, entry);
                    }
                },
            );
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

    /// Raised card container for `DockRowStyle::Cards`: subtle 1 px border, hover brightening,
    /// focused border highlight, urgent tint, or armed kill border + depleting bar. Never draws a
    /// left rail.
    fn card_ground(&mut self, rect: [f32; 4], look: Look) -> Option<[f32; 4]> {
        let t = self.theme;
        let radius = (t.radius_sm + 2.0).min(12.0);
        let style = if look.armed > 0.0 {
            (Color([0.95, 0.22, 0.12, 0.24]), HAZARD, 1.25)
        } else if look.urgent {
            (
                t.border_urgent.with_alpha(QUIET_URGENT_TINT),
                t.border_urgent.with_alpha(0.65),
                1.0,
            )
        } else if look.selected {
            (t.bg_selected.with_alpha(0.60), t.border_focused, 1.0)
        } else if look.hovered {
            (
                t.bg_raised.with_alpha(0.75),
                t.border_subtle.with_alpha(0.85),
                1.0,
            )
        } else {
            (
                t.bg_raised.with_alpha(0.42),
                t.border_subtle.with_alpha(0.70),
                1.0,
            )
        };
        self.row_box_with_radius(rect, style, look.armed, radius)
    }

    /// Left 26×26 state-tinted kind tile inside a card, returning the X coordinate where the
    /// two-line text stack starts.
    fn card_tile(&mut self, card: [f32; 4], glyph: &str, state_color: Color) -> f32 {
        if card[2] < CARD_PAD_X * 2.0 + CARD_TILE + 8.0 || card[3] < CARD_TILE + 4.0 {
            return card[0] + CARD_PAD_X;
        }
        let tile = [
            card[0] + CARD_PAD_X,
            card[1] + (card[3] - CARD_TILE) * 0.5,
            CARD_TILE,
            CARD_TILE,
        ];
        let tile_bg = mix_color(self.theme.bg_raised.with_alpha(0.92), state_color, 0.16);
        let _ = self.boxed(tile, BoxStyle::flat(tile_bg, self.theme.radius_sm, 0.14));
        let glyph_w = self.theme.text_width(glyph, self.caption_px);
        let gx = tile[0] + (tile[2] - glyph_w).max(0.0) * 0.5;
        let style = TextStyle {
            px: self.caption_px,
            color: state_color,
            z: 0.22,
        };
        self.text_in(glyph, gx, tile, tile[2], style);
        tile[0] + tile[2] + CARD_TILE_GAP
    }

    /// Vertical layout `(title_y, chip_y, chip_h)` for a card's two-line text stack.
    fn card_text_lines(&self, card: [f32; 4]) -> (f32, f32, f32) {
        let chip_h = (self.caption_px + 5.0).clamp(16.0, 20.0);
        let gap = 4.0;
        let stack_h = self.small_px + gap + chip_h;
        let top = card[1] + ((card[3] - stack_h) * 0.5).max(3.0);
        (top, top + self.small_px + gap, chip_h)
    }

    /// Line 2 of a card: optional inline tinted status chip (`pad_x = 5`, `radius = 3`,
    /// `bg = color @ 0.18`), followed by `6 px` gap and muted `harness · @workspace · shortened_cwd`.
    fn card_meta(&mut self, meta: CardMeta<'_>) {
        const SEP: &str = " · ";
        let t = self.theme;
        let px = self.caption_px;
        let mut x = meta.x_start;

        if let Some((label, color)) = meta.chip {
            let room = (meta.x_right - x).max(0.0);
            if room > CARD_CHIP_PAD_X * 2.0 + 4.0 {
                let chip_w = (t.text_width(label, px) + CARD_CHIP_PAD_X * 2.0).min(room);
                let chip_rect = [x, meta.chip_y, chip_w, meta.chip_h];
                let _ = self.boxed(chip_rect, BoxStyle::flat(color.with_alpha(0.18), 3.0, 0.14));
                let inner_w = (chip_w - CARD_CHIP_PAD_X * 2.0).max(0.0);
                let style = TextStyle { px, color, z: 0.22 };
                self.text_in(label, x + CARD_CHIP_PAD_X, chip_rect, inner_w, style);
                x += chip_w + CARD_CHIP_GAP;
            }
        }

        let avail = (meta.x_right - x).max(0.0);
        if avail < 6.0 {
            return;
        }
        let budget = t.cols_in(avail, px);
        if budget == 0 {
            return;
        }
        let cols = |s: &str| crate::display_width::display_width(s);
        let joined = |words: &[Word<'_>]| -> usize {
            words.iter().map(|w| cols(&w.text)).sum::<usize>()
                + words.len().saturating_sub(1) * cols(SEP)
        };

        let mut words = meta.lead;
        // Drop overflowing lead words from the back if ultra-narrow.
        while !words.is_empty() && joined(&words) > budget {
            words.pop();
        }
        let mut opt = meta.optional;
        while !opt.is_empty() && {
            let all = joined(&words) + joined(&opt) + cols(SEP) * usize::from(!words.is_empty());
            all > budget
        } {
            opt.remove(0);
        }
        words.extend(opt);

        let used = joined(&words);
        let sep = if words.is_empty() { 0 } else { cols(SEP) };
        if let Some((short, _)) = shorten_path(meta.path.trim(), budget.saturating_sub(used + sep))
        {
            words.push(Word {
                text: short.into(),
                color: t.text_muted.with_alpha(0.74),
            });
        }

        let meta_y = text_y_centered([x, meta.chip_y, avail, meta.chip_h], px);
        let last = words.len().saturating_sub(1);
        for (i, word) in words.into_iter().enumerate() {
            let room = (meta.x_right - x).max(0.0);
            if room < 4.0 {
                break;
            }
            let w = t.text_width(&word.text, px);
            let style = TextStyle {
                px,
                color: word.color,
                z: 0.22,
            };
            self.text(word.text, [x, meta_y], room, style);
            x += w;
            if i < last {
                let sep_room = (meta.x_right - x).max(0.0);
                if sep_room < 4.0 {
                    break;
                }
                let style = TextStyle {
                    px,
                    color: t.text_muted.with_alpha(0.40),
                    z: 0.22,
                };
                self.text(SEP, [x, meta_y], sep_room, style);
                x += t.text_width(SEP, px);
            }
        }
    }

    /// A `GROUPS` terminal or agent rendered as a raised 48 px card (`DockRowStyle::Cards`).
    fn card_terminal_row(&mut self, rect: [f32; 4], entry: &DockHiddenTerminalEntry) {
        let t = self.theme;
        let indent = (if entry.indented { DEPTH_STEP } else { 6.0 }).min((rect[2] * 0.2).max(0.0));
        let card_rect = [
            rect[0] + indent,
            rect[1],
            (rect[2] - indent).max(0.0),
            rect[3],
        ];

        let window = entry.window.as_ref();
        let look = Look {
            armed: armed_progress(entry.kill_armed_progress),
            urgent: window.is_some_and(|w| w.urgent),
            selected: window.is_some_and(|w| w.focused),
            hovered: self.hovers("dock:attach:", &entry.termd_id)
                || self.hovers("dock:kill_hidden:", &entry.termd_id)
                || window.is_some_and(|w| self.hovers_window(w.window_id)),
        };
        let Some(r) = self.card_ground(card_rect, look) else {
            return;
        };
        self.hit(join_prefix_str("dock:attach:", &entry.termd_id), r);

        let state = entry.agent.as_ref().map(|a| a.state);
        let tile_color = match state {
            Some(s) if s.is_busy() => s.color(t),
            _ if look.urgent => t.border_urgent.with_alpha(1.0),
            _ if look.selected => t.accent,
            Some(s) => s.color(t),
            None if entry.open => t.text_muted,
            None => t.text_muted.with_alpha(0.68),
        };
        let glyph = if entry.agent.is_some() { "◆" } else { ">_" };
        let text_x = self.card_tile(r, glyph, tile_color);

        let card_right = r[0] + r[2];
        let mut text_right = (card_right - BUTTON_COL).max(text_x);
        let has_button = look.hovered || look.selected || look.armed > 0.0;
        if has_button {
            let mut buttons = Row {
                rect: r,
                left: text_x,
                right: card_right - 6.0,
                tag_h: 14.0,
            };
            match (window, look.armed > 0.0) {
                (Some(w), false) => self.close_button(&mut buttons, w),
                (_, armed) => self.kill_button(&mut buttons, entry, armed),
            }
            if look.armed > 0.0 {
                text_right = text_right.min(buttons.right).max(text_x);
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
        let title_color = if look.selected || look.armed > 0.0 || entry.agent.is_some() {
            t.text_primary
        } else if entry.open {
            t.text_primary.with_alpha(0.92)
        } else {
            t.text_muted.with_alpha(0.88)
        };

        let (title_y, chip_y, chip_h) = self.card_text_lines(r);
        let title_room = (text_right - text_x).max(0.0);
        if title_room > 6.0 {
            self.text(
                title,
                [text_x, title_y],
                title_room,
                TextStyle {
                    px: self.small_px,
                    color: title_color,
                    z: 0.22,
                },
            );
        }

        let chip = state
            .map(|s| (s.word(), s.color(t)))
            .or_else(|| entry.new.then_some(("new", t.accent)));
        let mut lead = Vec::with_capacity(2);
        if state.is_none() && !entry.open {
            lead.push(Word {
                text: "hidden".into(),
                color: t.text_muted.with_alpha(0.72),
            });
        }
        if state.is_some() && entry.new {
            lead.push(Word {
                text: "new".into(),
                color: t.accent,
            });
        }
        let mut optional = Vec::with_capacity(2);
        if let Some(harness) = entry
            .agent
            .as_ref()
            .map(|a| a.harness.trim())
            .filter(|h| !h.is_empty())
        {
            optional.push(Word {
                text: harness.into(),
                color: t.text_muted.with_alpha(0.82),
            });
        }
        if let Some(ws) = window
            .filter(|w| !w.on_active_workspace && !w.workspace_name.is_empty())
            .map(|w| join_prefix_str("@", &w.workspace_name))
        {
            optional.push(Word {
                text: ws.into(),
                color: t.text_muted.with_alpha(0.86),
            });
        }

        self.card_meta(CardMeta {
            x_start: text_x,
            x_right: text_right,
            chip_y,
            chip_h,
            chip,
            lead,
            optional,
            path: &entry.subtitle,
        });
    }

    /// An `OTHER WINDOWS` entry rendered as a raised 48 px card (`DockRowStyle::Cards`).
    fn card_window_row(&mut self, rect: [f32; 4], entry: &DockSurfaceEntry) {
        let t = self.theme;
        let look = Look {
            armed: armed_progress(entry.kill_armed_progress),
            urgent: entry.urgent,
            selected: entry.focused,
            hovered: self.hovers_window(entry.window_id),
        };
        let Some(r) = self.card_ground(rect, look) else {
            return;
        };
        self.hit(join_prefix_u64("dock:win:", entry.window_id), r);

        let status = entry
            .status_badge
            .as_ref()
            .map(|(label, color)| {
                (
                    status_word(label).to_ascii_lowercase(),
                    Color(clean_color(*color)).with_alpha(0.95),
                )
            })
            .filter(|(label, _)| !label.is_empty());

        let tile_color = if let Some((_, color)) = &status {
            *color
        } else if look.urgent {
            t.border_urgent.with_alpha(1.0)
        } else if look.selected {
            t.accent
        } else {
            t.text_muted
        };
        let text_x = self.card_tile(r, window_kind_glyph(&entry.kind_badge), tile_color);

        let card_right = r[0] + r[2];
        let text_right = (card_right - BUTTON_COL).max(text_x);
        let has_button = look.hovered || look.selected || look.armed > 0.0;
        if has_button {
            let mut buttons = Row {
                rect: r,
                left: text_x,
                right: card_right - 6.0,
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
            t.text_primary.with_alpha(0.92)
        } else {
            t.text_muted
        };

        let (title_y, chip_y, chip_h) = self.card_text_lines(r);
        let title_room = (text_right - text_x).max(0.0);
        if title_room > 6.0 {
            self.text(
                title,
                [text_x, title_y],
                title_room,
                TextStyle {
                    px: self.small_px,
                    color: title_color,
                    z: 0.22,
                },
            );
        }

        let chip = status
            .as_ref()
            .map(|(label, color)| (label.as_str(), *color));
        let kind = entry.kind_badge.trim().to_ascii_lowercase();
        let mut optional = Vec::with_capacity(2);
        if !kind.is_empty() {
            optional.push(Word {
                text: kind.into(),
                color: t.text_muted.with_alpha(0.76),
            });
        }
        if !entry.on_active_workspace && !entry.workspace_name.is_empty() {
            optional.push(Word {
                text: join_prefix_str("@", &entry.workspace_name).into(),
                color: t.text_muted.with_alpha(0.86),
            });
        }
        self.card_meta(CardMeta {
            x_start: text_x,
            x_right: text_right,
            chip_y,
            chip_h,
            chip,
            lead: Vec::new(),
            optional,
            path: "",
        });
    }
}
