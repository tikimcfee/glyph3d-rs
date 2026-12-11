//! Team chips (hub-t9, phase 4b-2, 2026-12-05): a team group's header
//! shows its members' open tasks as chips beside its name, the lead's first,
//! each owner's run of chips apart from the next. A chip is world-space chrome
//! sized in screen px like the header's title: it shrinks and drops its text
//! as the wall zooms out, and is not drawn once too small to read or click.
//! Clicking one opens its task in the docked Tasks tab
//! (`wall.fleet.open tasks <id>`); hovering shows its full title.
//!
//! This module joins a team to its members' tasks and lays the chips out in
//! world units. It draws nothing (`native/src/wall/chrome.rs` does).

use std::collections::BTreeMap;

use crate::geom::{Point, Rect};
use crate::teams::{TeamCell, TeamPlan};

/// One open task as a chip shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChipTask {
    pub id: String,
    pub title: String,
    /// `open`, `in_progress`, `review`, `green` or `blocked`.
    pub state: String,
    /// Waiting on a decision (drawn with a marker).
    pub blocked_by_decision: bool,
}

/// One owner's open tasks, in the order the chips show them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerTasks {
    /// `name@host`.
    pub owner: String,
    pub tasks: Vec<ChipTask>,
}

/// The agents whose tasks a team's header shows: its lead, then the agent of
/// each terminal it holds, in cell order. A nested team's agents are left to
/// that team's own header. `agent_of` gives the agent a terminal shows.
pub fn members(plan: &TeamPlan, agent_of: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let mut out = vec![plan.lead.clone()];
    for cell in &plan.cells {
        if let TeamCell::Terminal(t) = cell {
            if let Some(a) = agent_of(t).filter(|a| !out.contains(a)) {
                out.push(a);
            }
        }
    }
    out
}

/// `members`' open tasks, owner by owner in that order, leaving out owners
/// with none. An agent no longer a member shows nothing here.
pub fn team_tasks(
    members: &[String],
    open_by_owner: &BTreeMap<String, Vec<ChipTask>>,
) -> Vec<OwnerTasks> {
    members
        .iter()
        .filter_map(|m| {
            let tasks = open_by_owner.get(m).filter(|t| !t.is_empty())?;
            Some(OwnerTasks {
                owner: m.clone(),
                tasks: tasks.clone(),
            })
        })
        .collect()
}

/// A chip's height, as a share of the header's.
const CHIP_HEIGHT: f64 = 0.7;
/// Its text's height, as a share of the chip's.
const CHIP_TEXT: f64 = 0.62;
/// Screen px: room inside a chip each side of its text, between chips, and
/// between one owner's chips and the next's, and after the team's name.
const CHIP_PAD_PX: f64 = 5.0;
const CHIP_GAP_PX: f64 = 4.0;
const OWNER_GAP_PX: f64 = 12.0;
const AFTER_NAME_PX: f64 = 14.0;
/// The widest a chip grows, in screen px.
pub const CHIP_MAX_PX: f64 = 180.0;
/// Below this text size (screen px) a chip shows no text, only its colour.
pub const CHIP_MIN_TEXT_PX: f64 = 7.0;
/// Below this chip height (screen px) no chip is drawn at all.
pub const CHIP_MIN_PX: f64 = 6.0;
/// The fewest characters a truncated label keeps (with its ellipsis).
const LABEL_MIN_CHARS: usize = 4;

/// Where a header's chips go, and how text is measured.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChipRoom {
    /// The team header's rect, world units.
    pub header: Rect,
    /// Where the team's name ends, world x.
    pub name_right: f64,
    /// Screen px per world unit.
    pub zoom: f64,
    /// The width of one character of chip text at unit height.
    pub char_unit: f64,
}

/// One chip, laid out.
#[derive(Clone, Debug, PartialEq)]
pub struct TeamChip {
    /// The task it opens; `None` for the "+N" chip standing for the rest.
    pub task_id: Option<String>,
    pub owner: String,
    pub rect: Rect,
    /// What it reads (truncated with an ellipsis), empty when too small for text.
    pub label: String,
    /// Its text's height, world units (0 with no text).
    pub text_height: f64,
    /// What hovering it shows: the full title and its owner.
    pub full: String,
    pub state: String,
    pub blocked_by_decision: bool,
    /// The pointer is over it: its full title is shown.
    pub hovered: bool,
    /// The fleet's work is stale (its feed is not running): drawn dimmed,
    /// the last known.
    pub stale: bool,
}

impl TeamChip {
    /// Whether `at` (world) is on it.
    pub fn contains(&self, at: Point) -> bool {
        self.rect.contains(at)
    }
}

/// `label` cut to `chars` characters, its last an ellipsis when cut.
fn truncate(label: &str, chars: usize) -> String {
    if label.chars().count() <= chars {
        label.to_string()
    } else {
        let mut s: String = label.chars().take(chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

/// `name` with `@host` when it has none and `host` is known: the fleet's task
/// owners and the graph's agents name one agent alike only once both are
/// qualified (either may be bare when its host is not yet read).
pub fn qualify(name: &str, host: &str) -> String {
    if name.contains('@') || host.is_empty() || name.is_empty() {
        name.to_string()
    } else {
        format!("{name}@{host}")
    }
}

/// Whether a header `header` world units tall draws chips at `zoom` at all
/// (too small, it shows none, and so shows no work).
pub fn header_draws_chips(header: &Rect, zoom: f64) -> bool {
    header.height() * CHIP_HEIGHT * zoom >= CHIP_MIN_PX
}

/// Lay out `owners`' chips in `room`, left to right after the team's name.
/// Chips that do not fit are counted on a last "+N" chip.
pub fn layout(room: &ChipRoom, owners: &[OwnerTasks]) -> Vec<TeamChip> {
    let z = room.zoom.max(1e-9);
    let px = |v: f64| v / z;
    let h = room.header.height() * CHIP_HEIGHT;
    if !header_draws_chips(&room.header, z) || owners.is_empty() {
        return Vec::new();
    }
    let text_h = h * CHIP_TEXT;
    let with_text = text_h * z >= CHIP_MIN_TEXT_PX;
    let char_w = room.char_unit * text_h;
    let (min_y, max_y) = (
        room.header.centre().y - h * 0.5,
        room.header.centre().y + h * 0.5,
    );
    let right = room.header.max_x - px(CHIP_PAD_PX);
    // A chip's width for `chars` characters of text (or a bare pill).
    let width_for = |chars: usize| {
        if with_text {
            (chars as f64 * char_w + 2.0 * px(CHIP_PAD_PX)).min(px(CHIP_MAX_PX))
        } else {
            h * 1.6
        }
    };
    let total: usize = owners.iter().map(|o| o.tasks.len()).sum();
    let more_width = |left: usize| width_for(format!("+{left}").chars().count());

    let mut out = Vec::new();
    let mut x = room.name_right + px(AFTER_NAME_PX);
    let mut placed = 0;
    'owners: for (oi, o) in owners.iter().enumerate() {
        if oi > 0 {
            x += px(OWNER_GAP_PX - CHIP_GAP_PX);
        }
        for t in &o.tasks {
            let left_after = total - placed - 1;
            // Room for this chip, and for a "+N" after it when more follow
            // (after an owner's gap, the wider, should the next be another's).
            let reserve = if left_after > 0 {
                px(OWNER_GAP_PX) + more_width(left_after)
            } else {
                0.0
            };
            let avail = right - x - reserve;
            let (label, w) = if with_text {
                let max_chars = ((avail.min(px(CHIP_MAX_PX)) - 2.0 * px(CHIP_PAD_PX)) / char_w)
                    .floor()
                    .max(0.0) as usize;
                let n = t.title.chars().count();
                if max_chars < LABEL_MIN_CHARS.min(n) {
                    break 'owners;
                }
                let label = truncate(&t.title, max_chars.min(n).max(1));
                let w = width_for(label.chars().count());
                (label, w)
            } else {
                (String::new(), width_for(0))
            };
            if w > avail {
                break 'owners;
            }
            out.push(TeamChip {
                task_id: Some(t.id.clone()),
                owner: o.owner.clone(),
                rect: Rect::new(x, min_y, x + w, max_y),
                label,
                text_height: if with_text { text_h } else { 0.0 },
                full: format!("{} · {} ({})", t.title, o.owner, t.state),
                state: t.state.clone(),
                blocked_by_decision: t.blocked_by_decision,
                hovered: false,
                stale: false,
            });
            placed += 1;
            x += w + px(CHIP_GAP_PX);
        }
    }
    let left = total - placed;
    if left > 0 {
        let w = more_width(left);
        if x + w <= right {
            out.push(TeamChip {
                task_id: None,
                owner: String::new(),
                rect: Rect::new(x, min_y, x + w, max_y),
                label: if with_text {
                    format!("+{left}")
                } else {
                    String::new()
                },
                text_height: if with_text { text_h } else { 0.0 },
                full: format!("{left} more open task{}", if left == 1 { "" } else { "s" }),
                state: String::new(),
                blocked_by_decision: false,
                hovered: false,
                stale: false,
            });
        }
    }
    out
}

/// One tab of a `tabs` column's header (2026-12-11): the terminal it
/// shows, sized and drawn like a [`TeamChip`]. Clicking one focuses its
/// terminal, which shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnTab {
    /// The terminal it shows.
    pub id: String,
    pub rect: Rect,
    /// Its terminal's name (truncated with an ellipsis), empty when too
    /// small for text.
    pub label: String,
    /// Its text's height, world units (0 with no text).
    pub text_height: f64,
    /// The column shows this tab's terminal.
    pub shown: bool,
}

impl ColumnTab {
    /// Whether `at` (world) is on it.
    pub fn contains(&self, at: Point) -> bool {
        self.rect.contains(at)
    }
}

/// Lay out a `tabs` column's tabs in `room`, left to right after its name:
/// `tabs` is each member's terminal id and name, and `shown` the one it
/// shows. Each tab is as wide as its name (up to [`CHIP_MAX_PX`]); when
/// they do not all fit they share the room evenly, names cut short, and
/// below a readable size they are bare pills. Every member keeps a tab.
pub fn tab_layout(
    room: &ChipRoom,
    tabs: &[(String, String)],
    shown: Option<&str>,
) -> Vec<ColumnTab> {
    let z = room.zoom.max(1e-9);
    let px = |v: f64| v / z;
    if !header_draws_chips(&room.header, z) || tabs.is_empty() {
        return Vec::new();
    }
    let h = room.header.height() * CHIP_HEIGHT;
    let text_h = h * CHIP_TEXT;
    let char_w = room.char_unit * text_h;
    let (min_y, max_y) = (
        room.header.centre().y - h * 0.5,
        room.header.centre().y + h * 0.5,
    );
    let left = room.name_right + px(AFTER_NAME_PX);
    let right = room.header.max_x - px(CHIP_PAD_PX);
    let gap = px(CHIP_GAP_PX);
    let n = tabs.len() as f64;
    let avail = (right - left - gap * (n - 1.0)).max(0.0);
    let natural = |name: &str| {
        (name.chars().count() as f64 * char_w + 2.0 * px(CHIP_PAD_PX)).min(px(CHIP_MAX_PX))
    };
    let total: f64 = tabs.iter().map(|(_, name)| natural(name)).sum();
    let even = avail / n;
    // Too narrow for a pill each: no tabs (the shown terminal is still drawn).
    if even < h {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(tabs.len());
    let mut x = left;
    for (id, name) in tabs {
        let w = if total <= avail { natural(name) } else { even };
        // (A hair of slack: a tab as wide as its name holds the whole name.)
        let max_chars = ((w - 2.0 * px(CHIP_PAD_PX)) / char_w + 1e-6)
            .floor()
            .max(0.0) as usize;
        let with_text = text_h * z >= CHIP_MIN_TEXT_PX
            && max_chars >= LABEL_MIN_CHARS.min(name.chars().count()).max(1);
        out.push(ColumnTab {
            id: id.clone(),
            rect: Rect::new(x, min_y, x + w, max_y),
            label: if with_text {
                truncate(name, max_chars.min(name.chars().count()).max(1))
            } else {
                String::new()
            },
            text_height: if with_text { text_h } else { 0.0 },
            shown: shown == Some(id.as_str()),
        });
        x += w + gap;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, title: &str) -> ChipTask {
        ChipTask {
            id: id.into(),
            title: title.into(),
            state: "in_progress".into(),
            blocked_by_decision: false,
        }
    }

    fn owner(name: &str, tasks: &[(&str, &str)]) -> OwnerTasks {
        OwnerTasks {
            owner: name.into(),
            tasks: tasks.iter().map(|(i, t)| task(i, t)).collect(),
        }
    }

    /// A header 400 units wide and 2 tall, its name ending at x 20.
    fn room(zoom: f64) -> ChipRoom {
        ChipRoom {
            header: Rect::new(0.0, 100.0, 400.0, 102.0),
            name_right: 20.0,
            zoom,
            char_unit: 0.6,
        }
    }

    #[test]
    fn members_are_the_lead_then_its_terminals_agents_and_tasks_follow_them() {
        let plan = TeamPlan {
            lead: "lead@m2".into(),
            cells: vec![
                TeamCell::Terminal("t1".into()),
                TeamCell::Team("sub@m2".into()),
                TeamCell::Terminal("t2".into()),
                TeamCell::Terminal("t3".into()),
            ],
            level: 1,
        };
        let agent_of = |t: &str| match t {
            "t1" => Some("lead@m2".to_string()),
            "t2" => Some("ui@m2".to_string()),
            _ => None,
        };
        let m = members(&plan, &agent_of);
        assert_eq!(m, ["lead@m2", "ui@m2"], "the nested team's are its own");
        let mut open = BTreeMap::new();
        open.insert("ui@m2".to_string(), vec![task("t-2", "menu fix")]);
        open.insert("lead@m2".to_string(), vec![task("t-1", "plan")]);
        open.insert("gone@m2".to_string(), vec![task("t-9", "left the team")]);
        let tasks = team_tasks(&m, &open);
        let order: Vec<&str> = tasks.iter().map(|o| o.owner.as_str()).collect();
        assert_eq!(
            order,
            ["lead@m2", "ui@m2"],
            "the lead's first; a non-member's none"
        );
        // A member leaving drops its tasks from the header on the next join.
        let tasks = team_tasks(&m[..1], &open);
        assert_eq!(tasks.len(), 1);
    }

    #[test]
    fn chips_follow_the_name_in_owner_order_with_a_gap_between_owners() {
        let owners = [
            owner("lead@m2", &[("t-1", "plan"), ("t-2", "ship")]),
            owner("ui@m2", &[("t-3", "menu")]),
        ];
        let chips = layout(&room(20.0), &owners);
        let ids: Vec<&str> = chips.iter().filter_map(|c| c.task_id.as_deref()).collect();
        assert_eq!(ids, ["t-1", "t-2", "t-3"]);
        assert!(chips[0].rect.min_x > 20.0, "after the name");
        let gap = |a: &TeamChip, b: &TeamChip| b.rect.min_x - a.rect.max_x;
        assert!(
            gap(&chips[1], &chips[2]) > gap(&chips[0], &chips[1]),
            "owners apart"
        );
        // Centred in the header, within it.
        for c in &chips {
            assert!(c.rect.min_y > 100.0 && c.rect.max_y < 102.0);
            assert!(c.label.chars().count() == 4 && c.text_height > 0.0);
        }
        assert!(chips[2].full.contains("menu") && chips[2].full.contains("ui@m2"));
    }

    #[test]
    fn labels_truncate_as_the_wall_zooms_out_then_lose_their_text_then_go() {
        let long = "review the clip gestures and the tie line preview";
        let owners = [owner("lead@m2", &[("t-1", long)])];
        // Close: the whole title, if it fits the widest a chip grows.
        let close = layout(&room(60.0), &owners);
        assert!(close[0].label.ends_with('…'), "capped at CHIP_MAX_PX");
        let close_w = (close[0].rect.width()) * 60.0;
        assert!(close_w <= CHIP_MAX_PX + 1e-6, "{close_w}");
        // A wide room and short titles keep the whole title.
        let short = layout(&room(60.0), &[owner("lead@m2", &[("t-1", "plan")])]);
        assert_eq!(short[0].label, "plan");
        // Mid zoom: text still, a little smaller on screen.
        let mid = layout(&room(10.0), &owners);
        assert!(mid[0].text_height * 10.0 >= CHIP_MIN_TEXT_PX && !mid[0].label.is_empty());
        // Far out: a coloured pill, no text.
        let far = layout(&room(6.0), &owners);
        assert!(far[0].label.is_empty() && far[0].text_height == 0.0);
        // Further: nothing.
        assert!(layout(&room(4.0), &owners).is_empty());
    }

    #[test]
    fn chips_that_do_not_fit_are_counted_on_a_last_plus_chip() {
        let many: Vec<(String, String)> = (0..100)
            .map(|i| (format!("t-{i}"), format!("task number {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = many.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let chips = layout(&room(20.0), &[owner("lead@m2", &refs)]);
        let last = chips.last().unwrap();
        assert!(last.task_id.is_none(), "{last:?}");
        let shown = chips.len() - 1;
        assert_eq!(last.label, format!("+{}", 100 - shown));
        assert!(last.rect.max_x <= 400.0, "all within the header");
        assert!(chips.windows(2).all(|w| w[0].rect.max_x < w[1].rect.min_x));
    }

    #[test]
    fn truncation_keeps_an_ellipsis_and_a_few_characters() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
        // A header only just wider than the name: the first chip truncates.
        let narrow = ChipRoom {
            header: Rect::new(0.0, 100.0, 34.0, 102.0),
            ..room(20.0)
        };
        let chips = layout(
            &narrow,
            &[owner("lead@m2", &[("t-1", "a long task title")])],
        );
        assert_eq!(chips.len(), 1, "{chips:?}");
        assert!(chips[0].label.ends_with('…') && chips[0].label.chars().count() >= 4);
        assert!(chips[0].rect.max_x <= 34.0);
    }

    #[test]
    fn the_plus_chip_survives_an_overflow_at_an_owner_boundary() {
        // Sweep the header's width so the overflow falls at every point,
        // owner boundaries included: whenever a chip is left out, a "+N"
        // chip counts it, within the header.
        let owners = [
            owner("lead@m2", &[("t-1", "plan"), ("t-2", "ship")]),
            owner("ui@m2", &[("t-3", "menu"), ("t-4", "tests")]),
            owner("db@m2", &[("t-5", "schema")]),
        ];
        // (Five chips fit by about x 38: sweep the widths before that.)
        for step in 0..1000 {
            let right = 21.0 + step as f64 * 0.02;
            let r = ChipRoom {
                header: Rect::new(0.0, 100.0, right, 102.0),
                ..room(20.0)
            };
            let chips = layout(&r, &owners);
            let shown = chips.iter().filter(|c| c.task_id.is_some()).count();
            if shown < 5 && !chips.is_empty() {
                let last = chips.last().unwrap();
                assert!(
                    last.task_id.is_none() && last.label == format!("+{}", 5 - shown),
                    "header to {right}: {chips:?}"
                );
            }
            assert!(chips.iter().all(|c| c.rect.max_x <= right + 1e-9));
        }
    }

    #[test]
    fn bare_names_qualify_with_their_host_and_only_a_drawable_header_draws_chips() {
        assert_eq!(qualify("ui", "m2"), "ui@m2");
        assert_eq!(qualify("ui@hub", "m2"), "ui@hub");
        assert_eq!(qualify("ui", ""), "ui");
        assert!(header_draws_chips(&room(20.0).header, 20.0));
        assert!(!header_draws_chips(&room(20.0).header, 3.0));
    }

    #[test]
    fn a_tabs_header_gives_every_member_a_tab_after_the_name_the_shown_one_marked() {
        let tabs = vec![
            ("t1".to_string(), "lead".to_string()),
            ("t2".to_string(), "worker".to_string()),
            ("t3".to_string(), "critic".to_string()),
        ];
        let laid = tab_layout(&room(40.0), &tabs, Some("t2"));
        assert_eq!(laid.len(), 3);
        let ids: Vec<&str> = laid.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["t1", "t2", "t3"]);
        assert!(laid[0].rect.min_x > 20.0, "after the name");
        assert!(laid.windows(2).all(|w| w[0].rect.max_x < w[1].rect.min_x));
        assert_eq!(laid.iter().filter(|t| t.shown).count(), 1);
        assert!(laid[1].shown);
        assert_eq!(laid[1].label, "worker");
        assert!(
            laid.iter().all(|t| !t.label.is_empty()),
            "a tab as wide as its name shows it: {laid:?}"
        );
        assert!(laid[1].contains(laid[1].rect.centre()));
    }

    #[test]
    fn a_tab_as_wide_as_its_name_keeps_the_whole_name() {
        // A zoom and glyph width where the name's width, divided back by the
        // glyph width, falls a hair under the name's length.
        let room = ChipRoom {
            char_unit: 0.55,
            ..room(8.25)
        };
        let tabs = vec![("t1".to_string(), "lead".to_string())];
        let laid = tab_layout(&room, &tabs, Some("t1"));
        assert_eq!(laid[0].label, "lead");
    }

    #[test]
    fn tabs_too_many_for_the_header_share_it_evenly_and_too_small_draw_none() {
        let tabs: Vec<(String, String)> = (0..12)
            .map(|i| (format!("t{i}"), format!("a-rather-long-agent-name-{i}")))
            .collect();
        let laid = tab_layout(&room(40.0), &tabs, Some("t0"));
        assert_eq!(laid.len(), 12, "every member keeps a tab");
        assert!(laid.last().unwrap().rect.max_x <= 400.0);
        let w0 = laid[0].rect.width();
        assert!(laid.iter().all(|t| (t.rect.width() - w0).abs() < 1e-9));
        assert!(tab_layout(&room(0.5), &tabs, Some("t0")).is_empty());
    }
}
