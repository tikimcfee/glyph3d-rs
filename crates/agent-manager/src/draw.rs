//! The screen as one `glyph-ui` draw list: the page tabs (a rail, or a row when narrow), the
//! page's list, the detail pane, the footer, and the confirmation over them. Hit boxes name
//! what a click picks.

use agent_manager_core::{clip, Model};
use chrono::{DateTime, Local, Utc};
use glyph_ui::{ThemeTokens, UiDrawList, UiHitBox, UiRect, UiText};

use crate::nav::{is_waiting, Nav};
use crate::pages::{self, Item, Row, Tab, Tone};

/// The colours. Dark (Stage's own tokens) by default; light behind `--light`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    pub bg: [f32; 4],
    rail: [f32; 4],
    panel: [f32; 4],
    line: [f32; 4],
    ink: [f32; 4],
    muted: [f32; 4],
    accent: [f32; 4],
    on_accent: [f32; 4],
    select: [f32; 4],
    good: [f32; 4],
    warn: [f32; 4],
    bad: [f32; 4],
    scrim: [f32; 4],
}

const fn rgb(hex: u32) -> [f32; 4] {
    [
        ((hex >> 16) & 0xFF) as f32 / 255.0,
        ((hex >> 8) & 0xFF) as f32 / 255.0,
        (hex & 0xFF) as f32 / 255.0,
        1.0,
    ]
}

fn opaque(c: glyph_ui::Color) -> [f32; 4] {
    [c.0[0], c.0[1], c.0[2], 1.0]
}

impl Palette {
    pub fn dark() -> Palette {
        let t = ThemeTokens::dark();
        Palette {
            bg: opaque(t.bg_bar),
            rail: opaque(t.bg_panel),
            panel: opaque(t.bg_panel),
            line: opaque(t.border_subtle),
            ink: opaque(t.text_primary),
            muted: opaque(t.text_muted),
            accent: opaque(t.accent),
            on_accent: opaque(t.bg_bar),
            select: opaque(t.bg_selected),
            good: rgb(0x6FD39A),
            warn: rgb(0xF2B45A),
            bad: rgb(0xFF7B6B),
            scrim: [0.0, 0.0, 0.0, 0.45],
        }
    }

    pub fn light() -> Palette {
        Palette {
            bg: rgb(0xF6F5F1),
            rail: rgb(0xECEAE4),
            panel: rgb(0xFFFFFF),
            line: rgb(0xDDDAD2),
            ink: rgb(0x24262B),
            muted: rgb(0x85878D),
            accent: rgb(0x3A64C8),
            on_accent: rgb(0xFFFFFF),
            select: rgb(0xE2E9F7),
            good: rgb(0x2F7D4F),
            warn: rgb(0xB0700F),
            bad: rgb(0xC0392B),
            scrim: [0.1, 0.1, 0.12, 0.25],
        }
    }

    fn tone(&self, t: Tone) -> [f32; 4] {
        match t {
            Tone::Normal => self.ink,
            Tone::Muted => self.muted,
            Tone::Good => self.good,
            Tone::Warn => self.warn,
            Tone::Bad => self.bad,
        }
    }
}

const CLEAR: [f32; 4] = [0.0; 4];
const RAIL_W: f32 = 196.0;
const PAD: f32 = 24.0;
const ROW_H: f32 = 30.0;
const TEXT_PX: f32 = 15.0;
const LIST_TOP: f32 = 80.0;
const FOOTER_H: f32 = 40.0;

/// Draws onto a `w`×`h` list, measuring text with `aspect` (a glyph's width over its size).
struct Pen {
    dl: UiDrawList,
    aspect: f32,
    p: Palette,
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
    fn width(&self, text: &str, px: f32) -> f32 {
        px * self.aspect * text.chars().count() as f32
    }
}

/// Where the tabs, the list and the detail pane go in a `w`×`h` window. Narrow windows
/// (a Stage tile) get the tabs in a row across the top and the detail under the list.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// The rail's width; 0 when the tabs are a row.
    pub rail_w: f32,
    pub list: [f32; 4],
    pub detail: Option<[f32; 4]>,
}

impl Layout {
    pub fn new((w, h): (f32, f32), has_detail: bool) -> Layout {
        let narrow = w < 1100.0;
        let rail_w = if narrow { 0.0 } else { RAIL_W };
        let (x, y) = (
            rail_w + PAD,
            if narrow { LIST_TOP + 40.0 } else { LIST_TOP },
        );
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

/// The columns that fit `chars` characters, dropping the least important first. The last
/// kept column takes what is left and needs at least 12.
pub fn fitting_columns(tab: Tab, chars: usize) -> Vec<usize> {
    let cols = tab.columns();
    let mut keep: Vec<usize> = (0..cols.len()).collect();
    for drop in tab.drop_order() {
        let fixed: usize = keep[..keep.len() - 1].iter().map(|&c| cols[c].1).sum();
        if fixed + 12 <= chars {
            break;
        }
        keep.retain(|c| c != drop);
    }
    keep
}

/// `2026-11-19T10:00:00Z` as a person reads it: "Nov 19, 10:00am (3d ago)".
pub fn friendly_dates(line: &str, now: DateTime<Utc>) -> String {
    line.split(' ')
        .map(|word| match DateTime::parse_from_rfc3339(word) {
            Ok(t) => {
                let t = t.with_timezone(&Utc);
                let local = t.with_timezone(&Local).format("%b %-d, %-I:%M%P");
                format!("{local} ({})", ago(t, now))
            }
            Err(_) => word.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How long ago `then` was: "just now", "12m ago".
pub fn ago(then: DateTime<Utc>, now: DateTime<Utc>) -> String {
    match agent_manager_core::human_age(&then.to_rfc3339(), now).as_str() {
        "now" | "" => "just now".to_string(),
        a => format!("{a} ago"),
    }
}

/// What the page says about where its data comes from.
pub struct Source<'a> {
    /// The footer's plain sentence: "Live · updated 2m ago", "Demo data".
    pub footer: &'a str,
    /// Why there is nothing to show, when there is no bus.
    pub offline: Option<&'a str>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "one call site: the whole screen's inputs"
)]
pub fn screen(
    model: &Model,
    nav: &Nav,
    rows: &[Row],
    (w, h): (f32, f32),
    aspect: f32,
    palette: Palette,
    source: &Source<'_>,
    now: DateTime<Utc>,
) -> UiDrawList {
    let mut pen = Pen {
        dl: UiDrawList::new(w, h),
        aspect,
        p: palette,
        text_z: 2.0,
    };
    let p = palette;
    pen.rect([0.0, 0.0, w, h], p.bg, 0.0, 0.0);
    let tab = nav.tab();
    let at = Layout::new((w, h), tab != Tab::Usage);
    let x0 = at.rail_w + PAD;
    let top = if at.rail_w > 0.0 {
        rail(&mut pen, model, nav, at.rail_w, h);
        pen.text(x0, 26.0, tab.label(), p.ink, 26.0, at.list[2]);
        28.0
    } else {
        tab_row(&mut pen, nav, w);
        64.0
    };

    // The host chip and the search field.
    let host = nav.filter.host.as_deref().unwrap_or("all hosts");
    let chip_w = pen.width(host, 13.0) + 24.0;
    let chip = [w - PAD - chip_w, top, chip_w, 28.0];
    pen.rect(chip, p.panel, 14.0, 1.0);
    pen.text(chip[0] + 12.0, top + 6.0, host, p.ink, 13.0, chip_w);
    pen.hit("host".into(), chip);
    let left = if at.rail_w > 0.0 {
        x0 + pen.width(tab.label(), 26.0) + PAD
    } else {
        x0
    };
    let search_w = 300.0f32.min(chip[0] - left - 12.0);
    if search_w > 80.0 {
        let search = [chip[0] - search_w - 12.0, top, search_w, 28.0];
        pen.rect(
            search,
            if nav.searching { p.panel } else { p.rail },
            14.0,
            1.0,
        );
        let (text, ink) = match (nav.searching, nav.filter.text.is_empty()) {
            (true, _) => (format!("{}▏", nav.filter.text), p.ink),
            (false, true) => ("/  filter".to_string(), p.muted),
            (false, false) => (nav.filter.text.clone(), p.ink),
        };
        pen.text(
            search[0] + 12.0,
            top + 6.0,
            &text,
            ink,
            13.0,
            search_w - 24.0,
        );
        pen.hit("search".into(), search);
    }

    list(&mut pen, nav, rows, at.list, source.offline);
    if let Some(panel) = at.detail.filter(|_| !rows.is_empty()) {
        let item = nav.selected(rows).and_then(|i| rows[i].item());
        detail(&mut pen, model, item, panel, now);
    }
    footer(&mut pen, nav, source.footer, at.rail_w, (w, h));
    if let Some(c) = &nav.confirm {
        confirm(&mut pen, &c.question, &c.command.line(), (w, h));
    }
    pen.dl
}

fn rail(pen: &mut Pen, model: &Model, nav: &Nav, rail_w: f32, h: f32) {
    let p = pen.p;
    pen.rect([0.0, 0.0, rail_w, h], p.rail, 0.0, 0.5);
    pen.text(PAD, 28.0, "Agent Manager", p.ink, 17.0, rail_w - PAD);
    for (i, tab) in Tab::ALL.into_iter().enumerate() {
        let y = 84.0 + i as f32 * 44.0;
        let r = [8.0, y, rail_w - 16.0, 36.0];
        let on = i == nav.tab_index;
        if on {
            pen.rect(r, p.select, 8.0, 1.0);
            pen.rect([8.0, y + 8.0, 3.0, 20.0], p.accent, 1.5, 1.5);
        }
        pen.hit(format!("tab:{i}"), r);
        pen.text(24.0, y + 9.0, &(i + 1).to_string(), p.muted, 14.0, 20.0);
        let ink = if on { p.ink } else { p.muted };
        pen.text(46.0, y + 8.0, tab.label(), ink, 16.0, 100.0);
        let n = pages::count(model, tab);
        let nw = pen.width(&n, 13.0);
        pen.text(rail_w - 28.0 - nw, y + 10.0, &n, p.muted, 13.0, nw + 2.0);
    }
}

/// The five pages as one row of words, for narrow windows.
fn tab_row(pen: &mut Pen, nav: &Nav, w: f32) {
    let p = pen.p;
    let mut x = PAD - 10.0;
    for (i, tab) in Tab::ALL.into_iter().enumerate() {
        let tw = pen.width(tab.label(), 15.0) + 20.0;
        if x + tw > w {
            break;
        }
        let r = [x, 16.0, tw, 32.0];
        let on = i == nav.tab_index;
        if on {
            pen.rect(r, p.select, 8.0, 1.0);
        }
        let ink = if on { p.ink } else { p.muted };
        pen.text(x + 10.0, 23.0, tab.label(), ink, 15.0, tw);
        pen.hit(format!("tab:{i}"), r);
        x += tw + 4.0;
    }
}

fn list(pen: &mut Pen, nav: &Nav, rows: &[Row], [x, y, w, h]: [f32; 4], offline: Option<&str>) {
    let p = pen.p;
    let tab = nav.tab();
    let cw = pen.width("m", TEXT_PX);
    let cols = tab.columns();
    let keep = fitting_columns(tab, ((w - 24.0) / cw) as usize);
    // Each kept column's x, in pixels from `x`.
    let mut xs: Vec<(usize, f32)> = Vec::new();
    let mut at = 12.0;
    for (n, &c) in keep.iter().enumerate() {
        xs.push((c, at));
        let room = if n + 1 == keep.len() {
            w - 12.0 - at
        } else {
            cols[c].1 as f32 * cw
        };
        pen.text(x + at, y + 6.0, cols[c].0, p.muted, 12.0, room);
        at += cols[c].1 as f32 * cw;
    }
    pen.rect([x, y + 26.0, w, 1.0], p.line, 0.0, 1.0);
    if rows.is_empty() {
        let why = match offline {
            Some(why) => why,
            None if nav.filter.text.is_empty() && nav.filter.host.is_none() => "Nothing here yet.",
            None => "Nothing matches the filter.",
        };
        pen.text(x + 12.0, y + 48.0, why, p.muted, TEXT_PX, w - 24.0);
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
                let label = text.to_uppercase();
                pen.text(x + 12.0, ry + 9.0, &label, p.muted, 12.0, w / 2.0);
                let nx = x + 12.0 + pen.width(&label, 12.0) + pen.width("  ", 12.0);
                pen.text(nx, ry + 9.0, note, p.muted, 12.0, x + w - nx - 12.0);
            }
            Row::Item {
                cells, tone, bar, ..
            } => {
                let r = [x, ry, w, ROW_H - 2.0];
                if Some(i) == selected {
                    pen.rect(r, p.select, 6.0, 1.0);
                }
                if let Some(id) = row.id() {
                    pen.hit(format!("item:{id}"), r);
                }
                for (k, &(c, cx)) in xs.iter().enumerate() {
                    let Some(cell) = cells.get(c).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    // A cell runs on to the next shown column that has text.
                    let next = xs[k + 1..]
                        .iter()
                        .find(|(n, _)| cells.get(*n).is_some_and(|s| !s.is_empty()));
                    let end = next.map_or(w - 12.0, |(_, nx)| nx - cw);
                    let toned = c > 0 && tab.status_column().is_none_or(|s| s == c);
                    let color = match tone {
                        Tone::Muted => p.muted,
                        t if toned => p.tone(*t),
                        _ => p.ink,
                    };
                    pen.text(x + cx, ry + 6.0, cell, color, TEXT_PX, end - cx);
                }
                let bar_at = xs.iter().find(|(c, _)| *c == 2).map(|(_, bx)| *bx);
                if let (Some(share), Some(bx)) = (bar, bar_at) {
                    let bw = 20.0 * cw;
                    pen.rect([x + bx, ry + 11.0, bw, 6.0], p.line, 3.0, 1.2);
                    let fill = match tone {
                        Tone::Normal => p.accent,
                        t => p.tone(*t),
                    };
                    let done = [x + bx, ry + 11.0, bw * share.clamp(0.0, 1.0), 6.0];
                    pen.rect(done, fill, 3.0, 1.4);
                }
            }
        }
    }
    if rows.len() > visible {
        let track = h - 34.0;
        let thumb = (track * visible as f32 / rows.len() as f32).max(24.0);
        let ty = y + 34.0 + (track - thumb) * first as f32 / (rows.len() - visible) as f32;
        pen.rect([x + w - 4.0, ty, 3.0, thumb], p.line, 1.5, 1.5);
    }
}

fn detail(
    pen: &mut Pen,
    model: &Model,
    item: Option<Item>,
    [x, y, w, h]: [f32; 4],
    now: DateTime<Utc>,
) {
    let p = pen.p;
    pen.rect([x, y, w, h], p.panel, 10.0, 0.8);
    let Some(item) = item else {
        let hint = "Select a row to see it here.";
        pen.text(x + 20.0, y + 20.0, hint, p.muted, TEXT_PX, w - 40.0);
        return;
    };
    let text = pages::detail(model, item, now);
    let mut ty = y + 18.0;
    let clean: Vec<String> = text
        .lines()
        .map(agent_manager_core::text::clean_line)
        .collect();
    let mut lines = clean.iter().map(String::as_str);
    let title = match item {
        Item::Agent { host, agent } => Some(model.view.hosts[host].agents[agent].name.as_str()),
        _ => lines.next(),
    };
    if let Some(title) = title {
        pen.text(x + 20.0, ty, title, p.ink, 17.0, w - 40.0);
        ty += 32.0;
    }
    let mut bottom = y + h - 16.0;
    if let Item::Agent { host, agent } = item {
        if is_waiting(&model.view, host, agent) {
            bottom -= 56.0;
            let by = y + h - 60.0;
            pen.rect([x + 16.0, by - 8.0, w - 32.0, 1.0], p.line, 0.0, 1.0);
            pen.text(x + 20.0, by + 10.0, "Waiting for you", p.warn, 14.0, 160.0);
            let mut bx = x + w - 20.0;
            for (id, label, fill) in [
                ("deny", "Deny  d", p.bad),
                ("approve", "Approve  a", p.accent),
            ] {
                let bw = pen.width(label, 14.0) + 28.0;
                bx -= bw;
                let r = [bx, by + 2.0, bw, 32.0];
                pen.rect(r, fill, 8.0, 1.2);
                pen.text(bx + 14.0, by + 10.0, label, p.on_accent, 14.0, bw);
                pen.hit(id.into(), r);
                bx -= 10.0;
            }
        }
    }
    for line in lines {
        if ty + 20.0 > bottom {
            break;
        }
        let ink = if line.starts_with(' ') {
            p.muted
        } else {
            p.ink
        };
        let line = friendly_dates(line, now);
        pen.text(x + 20.0, ty, &line, ink, 13.5, w - 40.0);
        ty += 21.0;
    }
}

fn footer(pen: &mut Pen, nav: &Nav, source: &str, rail_w: f32, (w, h): (f32, f32)) {
    let p = pen.p;
    let y = h - FOOTER_H + 12.0;
    let left = if nav.status.is_empty() {
        source
    } else {
        &nav.status
    };
    let x = rail_w + PAD;
    let keys = "↑↓ move   1–5 page   / filter   h host   a/d answer   q quit";
    let kw = pen.width(keys, 13.0);
    let room = w - x - PAD - kw - PAD;
    if room > 200.0 {
        pen.text(w - PAD - kw, y, keys, p.muted, 13.0, kw + 4.0);
        pen.text(x, y, left, p.muted, 13.0, room);
    } else {
        pen.text(x, y, left, p.muted, 13.0, w - x - PAD);
    }
}

fn confirm(pen: &mut Pen, question: &str, command: &str, (w, h): (f32, f32)) {
    let p = pen.p;
    pen.rect([0.0, 0.0, w, h], p.scrim, 0.0, 1.9);
    let bw = 560.0f32.min(w - 40.0);
    let bh = 210.0;
    let (bx, by) = ((w - bw) / 2.0, (h - bh) / 2.0);
    pen.rect([bx - 1.0, by - 1.0, bw + 2.0, bh + 2.0], p.line, 15.0, 3.4);
    pen.rect([bx, by, bw, bh], p.panel, 14.0, 3.5);
    pen.text_z = 4.0;
    let mut lines = question.lines();
    let first = lines.next().unwrap_or("");
    pen.text(bx + 28.0, by + 26.0, first, p.ink, 20.0, bw - 56.0);
    let why = lines.next().unwrap_or("");
    pen.text(bx + 28.0, by + 64.0, why, p.muted, 14.0, bw - 56.0);
    pen.text(bx + 28.0, by + 92.0, command, p.muted, 13.0, bw - 56.0);
    let mut x = bx + bw - 28.0;
    let buttons = [
        ("yes", "Confirm  y", p.accent, p.on_accent),
        ("no", "Cancel  esc", p.line, p.ink),
    ];
    for (id, label, fill, ink) in buttons {
        let lw = pen.width(label, 14.0) + 32.0;
        x -= lw;
        let r = [x, by + bh - 60.0, lw, 36.0];
        pen.rect(r, fill, 8.0, 3.8);
        pen.text(x + 16.0, by + bh - 50.0, label, ink, 14.0, lw);
        pen.hit(format!("confirm:{id}"), r);
        x -= 12.0;
    }
}
