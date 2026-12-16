//! The screen as one `glyph-ui` draw list: the rail, the page's list, the detail pane, the
//! footer, and the confirmation over them. Hit boxes name what a click picks.

use agent_manager_core::{clip, Model};
use chrono::{DateTime, Utc};
use glyph_ui::{UiDrawList, UiHitBox, UiRect, UiText};

use crate::nav::{is_waiting, Nav};
use crate::pages::{self, Item, Row, Tab, Tone};

const BG: [f32; 4] = rgb(0xF6F5F1);
const RAIL: [f32; 4] = rgb(0xECEAE4);
const PANEL: [f32; 4] = rgb(0xFFFFFF);
const LINE: [f32; 4] = rgb(0xDDDAD2);
const INK: [f32; 4] = rgb(0x24262B);
const MUTED: [f32; 4] = rgb(0x85878D);
const ACCENT: [f32; 4] = rgb(0x3A64C8);
const SELECT: [f32; 4] = rgb(0xE2E9F7);
const GOOD: [f32; 4] = rgb(0x2F7D4F);
const WARN: [f32; 4] = rgb(0xB0700F);
const BAD: [f32; 4] = rgb(0xC0392B);
const CLEAR: [f32; 4] = [0.0; 4];

const fn rgb(hex: u32) -> [f32; 4] {
    [
        ((hex >> 16) & 0xFF) as f32 / 255.0,
        ((hex >> 8) & 0xFF) as f32 / 255.0,
        (hex & 0xFF) as f32 / 255.0,
        1.0,
    ]
}

const RAIL_W: f32 = 196.0;
const PAD: f32 = 24.0;
const ROW_H: f32 = 30.0;
const TEXT_PX: f32 = 15.0;
const LIST_TOP: f32 = 112.0;
const FOOTER_H: f32 = 40.0;

/// Draws onto a `w`×`h` list, measuring text with `aspect` (a glyph's width over its size).
struct Pen {
    dl: UiDrawList,
    aspect: f32,
    /// Text sits above every rect drawn before it; raised for the confirmation.
    text_z: f32,
}

impl Pen {
    fn rect(&mut self, rect: [f32; 4], fill: [f32; 4], radius: f32, z: f32) {
        self.dl.rects.push(UiRect {
            rect,
            fill,
            border: CLEAR,
            border_width: 0.0,
            radius,
            corners: 0,
            z,
        });
    }
    fn text(&mut self, x: f32, y: f32, text: &str, color: [f32; 4], px: f32, max_w: f32) {
        let chars = (max_w / (px * self.aspect)).floor().max(0.0) as usize;
        if chars == 0 || text.is_empty() {
            return;
        }
        self.dl.texts.push(UiText {
            pos: [x, y],
            text: clip(text, chars),
            color,
            font_px: px,
            max_width: Some(max_w),
            z: self.text_z,
        });
    }
    fn hit(&mut self, id: String, rect: [f32; 4]) {
        self.dl.hit_boxes.push(UiHitBox { id, rect });
    }
    fn char_w(&self, px: f32) -> f32 {
        px * self.aspect
    }
}

fn tone_color(t: Tone) -> [f32; 4] {
    match t {
        Tone::Normal => INK,
        Tone::Muted => MUTED,
        Tone::Good => GOOD,
        Tone::Warn => WARN,
        Tone::Bad => BAD,
    }
}

/// Where the rail, the list and the detail pane go in a `w`×`h` window. Narrow windows
/// (a Stage tile) get a compact rail and the detail under the list.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub rail_w: f32,
    pub list: [f32; 4],
    pub detail: Option<[f32; 4]>,
}

impl Layout {
    pub fn new((w, h): (f32, f32), has_detail: bool) -> Layout {
        let rail_w = if w < 1100.0 { 64.0 } else { RAIL_W };
        let (x, y) = (rail_w + PAD, LIST_TOP - 32.0);
        let (cw, ch) = (w - x - PAD, h - y - FOOTER_H - 8.0);
        if !has_detail {
            return Layout {
                rail_w,
                list: [x, y, cw, ch],
                detail: None,
            };
        }
        if cw >= 900.0 {
            let list_w = (cw * 0.58).floor();
            Layout {
                rail_w,
                list: [x, y, list_w, ch],
                detail: Some([x + list_w + PAD, y, cw - list_w - PAD, ch]),
            }
        } else {
            let list_h = (ch * 0.55).floor();
            Layout {
                rail_w,
                list: [x, y, cw, list_h],
                detail: Some([x, y + list_h + 12.0, cw, ch - list_h - 12.0]),
            }
        }
    }
}

/// The first row shown, so the selected one stays in view.
pub fn first_row(selected: usize, total: usize, visible: usize) -> usize {
    selected
        .saturating_sub(visible.saturating_sub(3))
        .min(total.saturating_sub(visible))
}

pub fn screen(
    model: &Model,
    nav: &Nav,
    rows: &[Row],
    (w, h): (f32, f32),
    aspect: f32,
    now: DateTime<Utc>,
) -> UiDrawList {
    let mut pen = Pen {
        dl: UiDrawList::new(w, h),
        aspect,
        text_z: 2.0,
    };
    pen.rect([0.0, 0.0, w, h], BG, 0.0, 0.0);
    let tab = nav.tab();
    let at = Layout::new((w, h), tab != Tab::Usage);
    rail(&mut pen, model, nav, at.rail_w, h);
    let x0 = at.rail_w + PAD;

    // Title, host chip and search field.
    pen.text(x0, 26.0, tab.label(), INK, 26.0, at.list[2]);
    let host = nav.filter.host.as_deref().unwrap_or("all hosts");
    let chip_w = pen.char_w(13.0) * host.chars().count() as f32 + 24.0;
    let chip = [w - PAD - chip_w, 28.0, chip_w, 28.0];
    pen.rect(chip, PANEL, 14.0, 1.0);
    pen.text(chip[0] + 12.0, 34.0, host, INK, 13.0, chip_w);
    pen.hit("host".into(), chip);
    let title_w = pen.char_w(26.0) * tab.label().len() as f32 + PAD;
    let search_w = 300.0f32.min(chip[0] - x0 - title_w - 12.0);
    if search_w > 80.0 {
        let search = [chip[0] - search_w - 12.0, 28.0, search_w, 28.0];
        pen.rect(search, if nav.searching { PANEL } else { RAIL }, 14.0, 1.0);
        let (search_text, search_ink) = match (nav.searching, nav.filter.text.is_empty()) {
            (true, _) => (format!("{}▏", nav.filter.text), INK),
            (false, true) => ("/  filter".to_string(), MUTED),
            (false, false) => (nav.filter.text.clone(), INK),
        };
        pen.text(
            search[0] + 12.0,
            34.0,
            &search_text,
            search_ink,
            13.0,
            search_w - 24.0,
        );
        pen.hit("search".into(), search);
    }

    list(&mut pen, nav, rows, at.list);
    if let Some(panel) = at.detail {
        let item = nav.selected(rows).and_then(|i| rows[i].item());
        detail(&mut pen, model, item, panel, now);
    }

    footer(&mut pen, model, nav, (w, h));
    if let Some(c) = &nav.confirm {
        confirm(&mut pen, &c.question, &c.command.line(), (w, h));
    }
    pen.dl
}

fn rail(pen: &mut Pen, model: &Model, nav: &Nav, rail_w: f32, h: f32) {
    let compact = rail_w < RAIL_W;
    pen.rect([0.0, 0.0, rail_w, h], RAIL, 0.0, 0.5);
    if !compact {
        pen.text(PAD, 28.0, "Agent Manager", INK, 17.0, rail_w - PAD);
    }
    for (i, tab) in Tab::ALL.into_iter().enumerate() {
        let y = 84.0 + i as f32 * 44.0;
        let r = [8.0, y, rail_w - 16.0, 36.0];
        let on = i == nav.tab_index;
        if on {
            pen.rect(r, PANEL, 8.0, 1.0);
            pen.rect([8.0, y + 8.0, 3.0, 20.0], ACCENT, 1.5, 1.5);
        }
        pen.hit(format!("tab:{i}"), r);
        if compact {
            let label = &tab.label()[..2];
            pen.text(
                18.0,
                y + 9.0,
                label,
                if on { INK } else { MUTED },
                15.0,
                30.0,
            );
            continue;
        }
        pen.text(24.0, y + 9.0, &(i + 1).to_string(), MUTED, 14.0, 20.0);
        pen.text(
            50.0,
            y + 8.0,
            tab.label(),
            if on { INK } else { MUTED },
            16.0,
            100.0,
        );
        let n = pages::count(model, tab);
        let nw = pen.char_w(13.0) * n.chars().count() as f32;
        pen.text(rail_w - 28.0 - nw, y + 10.0, &n, MUTED, 13.0, nw + 2.0);
    }
}

fn list(pen: &mut Pen, nav: &Nav, rows: &[Row], [x, y, w, h]: [f32; 4]) {
    let tab = nav.tab();
    let cw = pen.char_w(TEXT_PX);
    // Column x positions, in pixels from `x`.
    let mut xs = Vec::new();
    let mut at = 12.0;
    for (label, chars) in tab.columns() {
        xs.push(at);
        let room = if *chars == 0 {
            w - at
        } else {
            *chars as f32 * cw
        };
        pen.text(x + at, y + 6.0, label, MUTED, 12.0, room.min(w - 12.0 - at));
        at += *chars as f32 * cw;
    }
    pen.rect([x, y + 26.0, w, 1.0], LINE, 0.0, 1.0);
    if rows.is_empty() {
        let why = if nav.filter.text.is_empty() && nav.filter.host.is_none() {
            "Nothing here yet."
        } else {
            "Nothing matches the filter."
        };
        pen.text(x + 12.0, y + 48.0, why, MUTED, TEXT_PX, w);
        return;
    }
    let visible = ((h - 34.0) / ROW_H).max(1.0) as usize;
    let selected = nav.selected(rows);
    let first = first_row(selected.unwrap_or(0), rows.len(), visible);
    for (n, (i, row)) in rows
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
        .enumerate()
    {
        let ry = y + 34.0 + n as f32 * ROW_H;
        match row {
            Row::Heading { text, note } => {
                pen.text(
                    x + 12.0,
                    ry + 9.0,
                    &text.to_uppercase(),
                    MUTED,
                    12.0,
                    w / 2.0,
                );
                let nx = x + 12.0 + pen.char_w(12.0) * (text.chars().count() as f32 + 2.0);
                pen.text(nx, ry + 9.0, note, MUTED, 12.0, x + w - nx - 12.0);
            }
            Row::Item {
                cells, tone, bar, ..
            } => {
                let r = [x, ry, w, ROW_H - 2.0];
                if Some(i) == selected {
                    pen.rect(r, SELECT, 6.0, 1.0);
                }
                pen.hit(format!("row:{i}"), r);
                for (c, cell) in cells.iter().enumerate() {
                    let Some(&cx) = xs.get(c).filter(|&&cx| cx < w - 12.0 - cw) else {
                        break;
                    };
                    // A cell runs on to the next column that has text.
                    let next = (c + 1..cells.len()).find(|&n| !cells[n].is_empty());
                    let end = next
                        .and_then(|n| xs.get(n))
                        .map_or(w - 12.0, |nx| nx - cw)
                        .min(w - 12.0);
                    let toned = c > 0 && tab.status_column().is_none_or(|s| s == c);
                    let color = match tone {
                        Tone::Muted => MUTED,
                        t if toned => tone_color(*t),
                        _ => INK,
                    };
                    pen.text(x + cx, ry + 6.0, cell, color, TEXT_PX, end - cx);
                }
                if let (Some(share), Some(&bx)) = (bar, xs.get(2)) {
                    let bw = 20.0 * cw;
                    pen.rect([x + bx, ry + 11.0, bw, 6.0], LINE, 3.0, 1.2);
                    let fill = tone_color(*tone);
                    let fill = if *tone == Tone::Normal { ACCENT } else { fill };
                    pen.rect(
                        [x + bx, ry + 11.0, bw * share.clamp(0.0, 1.0), 6.0],
                        fill,
                        3.0,
                        1.4,
                    );
                }
            }
        }
    }
    if rows.len() > visible {
        let track = h - 34.0;
        let thumb = (track * visible as f32 / rows.len() as f32).max(24.0);
        let ty = y + 34.0 + (track - thumb) * first as f32 / (rows.len() - visible) as f32;
        pen.rect([x + w - 4.0, ty, 3.0, thumb], LINE, 1.5, 1.5);
    }
}

fn detail(
    pen: &mut Pen,
    model: &Model,
    item: Option<Item>,
    [x, y, w, h]: [f32; 4],
    now: DateTime<Utc>,
) {
    pen.rect([x, y, w, h], PANEL, 10.0, 0.8);
    let Some(item) = item else {
        pen.text(
            x + 20.0,
            y + 20.0,
            "Select a row to see it here.",
            MUTED,
            TEXT_PX,
            w - 40.0,
        );
        return;
    };
    let text = pages::detail(model, item, now);
    let mut ty = y + 18.0;
    let mut lines = text.lines();
    let title = match item {
        Item::Agent { host, agent } => Some(model.view.hosts[host].agents[agent].name.as_str()),
        _ => lines.next(),
    };
    if let Some(title) = title {
        pen.text(x + 20.0, ty, title, INK, 17.0, w - 40.0);
        ty += 32.0;
    }
    let mut bottom = y + h - 16.0;
    if let Item::Agent { host, agent } = item {
        if is_waiting(&model.view, host, agent) {
            bottom -= 56.0;
            let by = y + h - 60.0;
            pen.rect([x + 16.0, by - 8.0, w - 32.0, 1.0], LINE, 0.0, 1.0);
            pen.text(x + 20.0, by + 10.0, "Waiting for you", WARN, 14.0, 160.0);
            let mut bx = x + w - 20.0;
            for (id, label, fill) in [("deny", "Deny  d", BAD), ("approve", "Approve  a", ACCENT)] {
                let bw = pen.char_w(14.0) * label.chars().count() as f32 + 28.0;
                bx -= bw;
                let r = [bx, by + 2.0, bw, 32.0];
                pen.rect(r, fill, 8.0, 1.2);
                pen.text(bx + 14.0, by + 10.0, label, PANEL, 14.0, bw);
                pen.hit(id.into(), r);
                bx -= 10.0;
            }
        }
    }
    for line in lines {
        if ty + 20.0 > bottom {
            break;
        }
        let ink = if line.starts_with(' ') { MUTED } else { INK };
        pen.text(x + 20.0, ty, line, ink, 13.5, w - 40.0);
        ty += 21.0;
    }
}

fn footer(pen: &mut Pen, model: &Model, nav: &Nav, (w, h): (f32, f32)) {
    let y = h - FOOTER_H + 4.0;
    let left = if !nav.status.is_empty() {
        nav.status.clone()
    } else {
        model.status_line()
    };
    let x = Layout::new((w, h), false).rail_w + PAD;
    let keys = "↑↓ move   1–5 page   / filter   h host   a/d answer   q quit";
    let kw = pen.char_w(13.0) * keys.chars().count() as f32;
    let room = w - x - PAD - kw - PAD;
    if room > 200.0 {
        pen.text(w - PAD - kw, y + 8.0, keys, MUTED, 13.0, kw + 4.0);
        pen.text(x, y + 8.0, &left, MUTED, 13.0, room);
    } else {
        pen.text(x, y + 8.0, &left, MUTED, 13.0, w - x - PAD);
    }
}

fn confirm(pen: &mut Pen, question: &str, command: &str, (w, h): (f32, f32)) {
    pen.rect([0.0, 0.0, w, h], [0.1, 0.1, 0.12, 0.25], 0.0, 1.9);
    pen.text_z = 4.0;
    let bw = 560.0f32.min(w - 40.0);
    let bh = 210.0;
    let (bx, by) = ((w - bw) / 2.0, (h - bh) / 2.0);
    pen.rect([bx, by, bw, bh], PANEL, 14.0, 3.5);
    let mut lines = question.lines();
    pen.text(
        bx + 28.0,
        by + 26.0,
        lines.next().unwrap_or(""),
        INK,
        20.0,
        bw - 56.0,
    );
    pen.text(
        bx + 28.0,
        by + 64.0,
        lines.next().unwrap_or(""),
        MUTED,
        14.0,
        bw - 56.0,
    );
    pen.text(bx + 28.0, by + 92.0, command, MUTED, 13.0, bw - 56.0);
    let mut x = bx + bw - 28.0;
    for (id, label, fill, ink) in [
        ("yes", "Confirm  ⏎", ACCENT, PANEL),
        ("no", "Cancel  esc", RAIL, INK),
    ] {
        let lw = pen.char_w(14.0) * label.chars().count() as f32 + 32.0;
        x -= lw;
        let r = [x, by + bh - 60.0, lw, 36.0];
        pen.rect(r, fill, 8.0, 3.8);
        pen.text(x + 16.0, by + bh - 50.0, label, ink, 14.0, lw);
        pen.hit(format!("confirm:{id}"), r);
        x -= 12.0;
    }
}
