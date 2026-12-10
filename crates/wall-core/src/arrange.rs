//! Arranging the wall (`wall.arrange`, 2026-12-10): one deterministic place
//! for everything on the canvas, so a person finds a terminal where it was
//! last time instead of hunting for it.
//!
//! What is placed is a *unit*: a top-level group (with every group nested in
//! it, moved as one block) or a terminal in no group. A unit keeps its own
//! size and inside; only its spot changes.
//!
//! The rule is a pure function of the units, and not of where they were:
//! - units gather in *sections* (an ordered key: this host's agents, then
//!   each other host's, then plain shells, when arranged by host), and each
//!   section starts a new row;
//! - inside a section units go in key order (their names), left to right,
//!   tops aligned, wrapping to a new row past the row width;
//! - the row width is what makes the whole roughly the shape of the view
//!   (`aspect`, width over height), but never less than the widest unit, and
//!   rounded up to a whole [`WIDTH_STEP`] so one unit more or less seldom
//!   re-wraps every row.
//!
//! The arrangement starts at `anchor`, the top-left corner it is to have, so
//! arranging an arranged wall moves nothing ([`arrange`] keeps its own first
//! spot), and the camera need not travel. Sizes and spots are world units,
//! y up, as everywhere in this crate ([`crate::geom`]).

use crate::geom::Point;

/// Row widths are a whole number of these world units.
pub const WIDTH_STEP: f64 = 64.0;

/// What sections an arrangement makes (the `arrangeBy` knob).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArrangeBy {
    /// This host's agents, then each other host's (by name), then terminals
    /// that are no agent's.
    #[default]
    Host,
    /// One section: everything by name.
    Name,
}

impl ArrangeBy {
    pub const fn as_str(self) -> &'static str {
        match self {
            ArrangeBy::Host => "host",
            ArrangeBy::Name => "name",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "host" => Some(ArrangeBy::Host),
            "name" => Some(ArrangeBy::Name),
            _ => None,
        }
    }

    /// The section of a unit whose first terminal is `terminal_id`.
    pub fn section_of(self, terminal_id: &str) -> (u8, String) {
        match self {
            ArrangeBy::Name => (0, String::new()),
            ArrangeBy::Host => match crate::names::agent_of_terminal_id(terminal_id) {
                Some(agent) => match agent.split_once('@') {
                    Some((_, host)) => (1, host.to_owned()),
                    None => (0, String::new()),
                },
                None => (2, String::new()),
            },
        }
    }
}

/// What one unit is, for arranging.
#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    /// A group's id or a terminal's.
    pub id: String,
    /// The section it goes in: rank first, then name.
    pub section: (u8, String),
    /// Its order inside the section (a name, folded to lower case by the caller).
    pub key: String,
    /// Its outer size (frame and header, or window and title bar).
    pub w: f64,
    pub h: f64,
}

/// The spacing an arrangement keeps, and the shape it aims for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spacing {
    /// Between two units in a row, and between rows of one section.
    pub gap: f64,
    /// Between the last row of a section and the first of the next.
    pub section_gap: f64,
    /// Width over height the whole should roughly have (the view's).
    pub aspect: f64,
}

/// Where a unit goes: the top-left corner of its outer box.
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    pub id: String,
    pub top_left: Point,
}

/// The units in the order they are placed: section, then key, then id (two
/// units with one name keep an order that does not hang on the caller's).
pub fn order(units: &[Unit]) -> Vec<&Unit> {
    let mut sorted: Vec<&Unit> = units.iter().collect();
    sorted.sort_by(|a, b| {
        a.section
            .cmp(&b.section)
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.id.cmp(&b.id))
    });
    sorted
}

/// The width rows wrap at for `units`.
pub fn row_width(units: &[Unit], spacing: Spacing) -> f64 {
    let widest = units.iter().map(|u| u.w).fold(0.0_f64, f64::max);
    let area: f64 = units
        .iter()
        .map(|u| (u.w + spacing.gap) * (u.h + spacing.gap))
        .sum();
    let aspect = if spacing.aspect.is_finite() && spacing.aspect > 0.0 {
        spacing.aspect
    } else {
        1.0
    };
    let aimed = (area * aspect).sqrt();
    let width = widest.max(aimed);
    (width / WIDTH_STEP).ceil().max(1.0) * WIDTH_STEP
}

/// Place `units`, the first at `anchor`.
pub fn arrange(units: &[Unit], anchor: Point, spacing: Spacing) -> Vec<Placed> {
    let width = row_width(units, spacing);
    let mut placed = Vec::with_capacity(units.len());
    let mut top = anchor.y;
    let mut x = anchor.x;
    let mut row_h = 0.0_f64;
    let mut section: Option<&(u8, String)> = None;
    for unit in order(units) {
        let new_section = section != Some(&unit.section);
        if new_section && section.is_some() {
            top -= row_h + spacing.section_gap;
            x = anchor.x;
            row_h = 0.0;
        } else if !new_section && x > anchor.x && x + unit.w > anchor.x + width {
            top -= row_h + spacing.gap;
            x = anchor.x;
            row_h = 0.0;
        }
        section = Some(&unit.section);
        placed.push(Placed {
            id: unit.id.clone(),
            top_left: Point::new(x, top),
        });
        x += unit.w + spacing.gap;
        row_h = row_h.max(unit.h);
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(id: &str, section: u8, w: f64, h: f64) -> Unit {
        Unit {
            id: id.into(),
            section: (section, format!("s{section}")),
            key: id.into(),
            w,
            h,
        }
    }

    const SPACING: Spacing = Spacing {
        gap: 10.0,
        section_gap: 40.0,
        aspect: 2.0,
    };

    fn spot<'a>(placed: &'a [Placed], id: &str) -> &'a Point {
        &placed.iter().find(|p| p.id == id).unwrap().top_left
    }

    #[test]
    fn units_go_in_section_then_name_order_from_the_anchor() {
        let units = vec![
            unit("b", 0, 100.0, 50.0),
            unit("shell", 2, 80.0, 40.0),
            unit("a", 0, 100.0, 60.0),
            unit("remote", 1, 90.0, 30.0),
        ];
        let placed = arrange(&units, Point::new(5.0, 7.0), SPACING);
        let ids: Vec<&str> = placed.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "remote", "shell"]);
        assert_eq!(*spot(&placed, "a"), Point::new(5.0, 7.0));
        assert_eq!(*spot(&placed, "b"), Point::new(115.0, 7.0));
        // Each section starts a row below the tallest of the last one.
        assert_eq!(*spot(&placed, "remote"), Point::new(5.0, 7.0 - 60.0 - 40.0));
        assert_eq!(
            *spot(&placed, "shell"),
            Point::new(5.0, 7.0 - 60.0 - 40.0 - 30.0 - 40.0)
        );
    }

    #[test]
    fn a_row_wraps_past_the_width_and_no_two_units_overlap() {
        let units: Vec<Unit> = (0..12)
            .map(|i| {
                unit(
                    &format!("u{i:02}"),
                    0,
                    100.0 + f64::from(i) * 7.0,
                    40.0 + f64::from(i % 3) * 20.0,
                )
            })
            .collect();
        let placed = arrange(&units, Point::new(0.0, 0.0), SPACING);
        let width = row_width(&units, SPACING);
        let rects: Vec<(f64, f64, f64, f64)> = placed
            .iter()
            .map(|p| {
                let u = units.iter().find(|u| u.id == p.id).unwrap();
                (
                    p.top_left.x,
                    p.top_left.y - u.h,
                    p.top_left.x + u.w,
                    p.top_left.y,
                )
            })
            .collect();
        let rows: std::collections::BTreeSet<i64> = rects.iter().map(|r| r.3 as i64).collect();
        assert!(rows.len() > 1, "twelve units wrap: {rows:?}");
        for (i, a) in rects.iter().enumerate() {
            // A row holds what fits (one unit alone may be wider than the row).
            assert!(a.2 <= width + 1e-9 || a.0 == 0.0, "{a:?} past {width}");
            for b in &rects[i + 1..] {
                let apart = a.2 + 1e-9 < b.0 + SPACING.gap
                    || b.2 + 1e-9 < a.0 + SPACING.gap
                    || a.1 >= b.3 + SPACING.gap - 1e-9
                    || b.1 >= a.3 + SPACING.gap - 1e-9;
                assert!(apart, "{a:?} and {b:?} are closer than the gap");
            }
        }
    }

    #[test]
    fn the_order_and_spots_hang_on_the_units_and_not_on_how_they_came() {
        let units = vec![
            unit("c", 0, 120.0, 50.0),
            unit("a", 0, 100.0, 50.0),
            unit("b", 1, 100.0, 70.0),
            unit("d", 0, 90.0, 30.0),
        ];
        let mut reversed = units.clone();
        reversed.reverse();
        let anchor = Point::new(-30.0, 12.0);
        let one = arrange(&units, anchor, SPACING);
        let two = arrange(&reversed, anchor, SPACING);
        assert_eq!(one, two);
        // The first unit sits at the anchor: arranging again moves nothing.
        assert_eq!(one[0].top_left, anchor);
    }

    #[test]
    fn by_host_puts_this_hosts_agents_first_then_each_other_host_then_shells() {
        let by = ArrangeBy::Host;
        assert_eq!(by.section_of("gx-lead"), (0, String::new()));
        assert_eq!(
            by.section_of("laptop/agents/agent-lead"),
            (1, "laptop".into())
        );
        assert_eq!(by.section_of("t3"), (2, String::new()));
        assert!(by.section_of("gx-lead") < by.section_of("hub/agents/agent-x"));
        assert!(by.section_of("hub/agents/agent-x") < by.section_of("laptop/agents/agent-x"));
        assert_eq!(
            ArrangeBy::Name.section_of("t3"),
            ArrangeBy::Name.section_of("gx-a")
        );
        for by in [ArrangeBy::Host, ArrangeBy::Name] {
            assert_eq!(ArrangeBy::parse(by.as_str()), Some(by));
        }
        assert_eq!(
            crate::settings::ARRANGE_BY_OPTIONS,
            [ArrangeBy::Host.as_str(), ArrangeBy::Name.as_str()]
        );
    }

    #[test]
    fn the_row_width_is_a_whole_step_and_at_least_the_widest_unit() {
        let units = vec![unit("wide", 0, 1000.0, 10.0), unit("small", 0, 10.0, 10.0)];
        let w = row_width(&units, SPACING);
        assert!(w >= 1000.0);
        assert_eq!(w % WIDTH_STEP, 0.0);
        // A view twice as wide makes rows wider, not narrower.
        let many: Vec<Unit> = (0..20)
            .map(|i| unit(&format!("{i}"), 0, 100.0, 60.0))
            .collect();
        let narrow = row_width(
            &many,
            Spacing {
                aspect: 1.0,
                ..SPACING
            },
        );
        let wide = row_width(
            &many,
            Spacing {
                aspect: 3.0,
                ..SPACING
            },
        );
        assert!(wide > narrow, "{wide} > {narrow}");
        // No units, or a view of no shape, still make one sane width.
        assert_eq!(row_width(&[], SPACING), WIDTH_STEP);
        assert!(row_width(
            &many,
            Spacing {
                aspect: f64::NAN,
                ..SPACING
            }
        )
        .is_finite());
    }
}
