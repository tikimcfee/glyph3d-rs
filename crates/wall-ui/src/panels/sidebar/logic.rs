//! Pure logic, layout constants, and row token/tooltip formatting for the sidebar (no `egui`).

use wall_core::sidebar::{EntryRow, SectionKind, SidebarRow};

use super::super::format_verb_line;

pub(super) const SIDEBAR_AREA_ID: &str = "wall_sidebar_panel";
pub(super) const DEFAULT_CLOSE_HOLD_MS: u64 = 450;

pub(super) const ROW_H: f32 = 22.0;
/// Height of a terminal or agent row: vertical padding plus primary line (name
/// & status/tools) and subtitle line (fleet membership, model, group & host).
pub(super) const ENTRY_ROW_H: f32 = 40.0;
/// Vertical center of the primary line inside an entry row.
pub(super) const ENTRY_LINE1_OFFSET: f32 = 13.0;
/// Vertical center of the subtitle line inside an entry row.
pub(super) const ENTRY_LINE2_OFFSET: f32 = 29.0;
/// Air above every header but the list's first row.
pub(super) const SECTION_GAP: f32 = 4.0;
/// Where an entry's name starts: past the group chip and the status marker.
pub(super) const NAME_X: f32 = 31.0;
/// The name keeps this much (or all of it, when shorter) before a status
/// word or `hidden` tag is allowed beside it.
pub(super) const NAME_MIN_W: f32 = 80.0;
/// How wide `paint_fleet_ship`'s mark is, in points.
pub(super) const SHIP_W: f32 = 11.0;
/// How far an agent's mark and status are dimmed while the fleet feed is down: what
/// they say is as of the notice's time, and must not read as live.
pub(super) const STALE_FADE: f32 = 0.4;

pub(super) fn push_cmd(out: &mut Vec<String>, cmd: &[String]) {
    if !cmd.is_empty() {
        out.push(format_verb_line(cmd));
    }
}

/// What `app.where` prints for a drawn row: [`SidebarRow::token`], then a
/// header's count by host (`g:g-1[laptop-2=2,workstation=1]`, `h:workstation[3]`)
/// or an agent's status (`t:gx-lead+lead@laptop-2=processing`).
pub(super) fn report_token(row: &SidebarRow) -> String {
    let by_host = |hosts: &[wall_core::sidebar::HostCount]| -> String {
        hosts
            .iter()
            .map(|h| {
                let host = if h.host.is_empty() {
                    "local"
                } else {
                    h.host.as_str()
                };
                format!("{host}={}", h.count)
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    let token = match row {
        SidebarRow::Group(g) => format!("{}[{}]", row.token(), by_host(&g.hosts)),
        SidebarRow::Section(s) => match s.kind {
            SectionKind::NoGroup => format!("{}[{}]", row.token(), by_host(&s.hosts)),
            SectionKind::Host if s.offline => format!("{}[{},offline]", row.token(), s.count),
            SectionKind::Host => format!("{}[{}]", row.token(), s.count),
        },
        SidebarRow::Entry(e) => match &e.agent {
            Some(a) => format!("{}={}", row.token(), a.status.word()),
            None => row.token(),
        },
    };
    token
        .chars()
        .map(|c| {
            if c.is_whitespace() || c == ';' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// An entry's lines whole: its name, then its model, group and remote host (what its two
/// fixed lines may cut).
pub(super) fn entry_whole_text(e: &EntryRow) -> String {
    let mut sub = Vec::new();
    if let Some(model) = e.agent.as_ref().and_then(|a| a.model_label()) {
        sub.push(model.to_string());
    }
    if let Some(chip) = &e.chip {
        sub.push(chip.name.clone());
    }
    if let Some(host) = &e.host_tag {
        sub.push(format!("@{host}"));
    }
    if sub.is_empty() {
        e.name.clone()
    } else {
        format!("{}\n{}", e.name, sub.join(" · "))
    }
}

pub(super) fn entry_tooltip(e: &EntryRow) -> String {
    let mut tip = e.tooltip.clone();
    if let Some(offers) = e.agent.as_ref().and_then(|a| a.offers.as_ref()) {
        let mut notes = Vec::new();
        for (name, o) in [
            ("approve", &offers.approve),
            ("deny", &offers.deny),
            ("resume", &offers.resume),
            ("revive", &offers.revive),
            ("cleanup", &offers.cleanup),
        ] {
            if o.ready {
                notes.push(format!("{name}: ready"));
            } else if !o.why_off.is_empty() {
                notes.push(format!("{name}: {}", o.why_off));
            }
        }
        if !notes.is_empty() {
            if !tip.is_empty() {
                tip.push('\n');
            }
            tip.push_str(&notes.join(" · "));
        }
    }
    tip
}
