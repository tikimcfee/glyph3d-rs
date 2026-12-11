//! The wall's strips, as a read-only view (`out/WALL-STRIPS-2026-12-11.md`).
//!
//! The wall lays its units (columns: a group, or a terminal on its own) out in rows,
//! each an ordered strip. [`StripsView`] is what a downstream reader (the kit's
//! minimap, the overview) sees of them: plain data, rebuilt by the wall each time it
//! is asked, never written back. Who owns what is in the design note's contract
//! (`out/wall-port/strips-contract-2026-12-11.md`).

use crate::geom::Rect;

/// One unit on a strip: a column (a group's id) or a terminal on its own.
#[derive(Clone, Debug, PartialEq)]
pub struct UnitView {
    /// The group id for a column, the terminal id for a lone terminal.
    pub id: String,
    /// Whether `id` names a group.
    pub group: bool,
    /// The name a person reads: the group's or terminal's shown name.
    pub label: String,
    /// The unit's box in world coordinates (frame, header and title bars included).
    pub rect: Rect,
    /// Whether the focused terminal is in this unit.
    pub focused: bool,
    /// Whether an agent in this unit is waiting on a person.
    pub attention: bool,
}

/// One row: a strip of units, left to right.
#[derive(Clone, Debug, PartialEq)]
pub struct RowView {
    /// Stable id of the row (`host:` for this host's agents, `host:<name>` for
    /// another host's, `shells`, `row:<n>` for one a person made).
    pub id: String,
    /// What the row is called on screen.
    pub label: String,
    pub units: Vec<UnitView>,
}

/// Everything a minimap needs: the rows, units off the rows, and where the camera is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StripsView {
    /// The rows, top to bottom.
    pub rows: Vec<RowView>,
    /// Units that sit on no row (floated by a person, or every unit while strips
    /// are off).
    pub floating: Vec<UnitView>,
    /// The part of the world the camera shows, beside the UI that covers the canvas.
    pub viewport: Rect,
    /// The union of every unit's rect and the viewport: the minimap's extent.
    pub bounds: Rect,
}

impl StripsView {
    /// Every unit, rows first (top to bottom, left to right), then floating ones.
    pub fn units(&self) -> impl Iterator<Item = &UnitView> {
        self.rows
            .iter()
            .flat_map(|r| r.units.iter())
            .chain(self.floating.iter())
    }
}
