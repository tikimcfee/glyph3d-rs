//! Read-only desktop views for downstream readers (`out/wall-port/desktops-contract-2026-12-11.md`).
//!
//! Each group on the wall is a desktop (a horizontal strip of columns, each
//! column a stack of panes shown stacked or tabbed). [`DesktopsView`] and
//! [`DesktopView`] are plain data rebuilt by [`crate::wall::Wall`] on call for
//! the kit's minimap, the overview, and the Wall side-panel list — never written
//! back.

use crate::geom::Rect;

/// One column inside a desktop, as a reader (minimap, Wall list) sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopColumnView {
    /// Bounding box of this column's visible pane(s) in world coordinates.
    pub rect: Rect,
    /// Unhidden pane ids in this column, top to bottom (or tab order).
    pub panes: Vec<String>,
    /// Index of the active pane within `panes` (`0` when `panes` is empty).
    pub active_pane: usize,
    /// Whether this column is the desktop's active column.
    pub active: bool,
    /// Whether this column displays its panes as tabs rather than stacked.
    pub tabbed: bool,
    /// Whether this column is toggled to full desktop width (`⌘F`).
    pub full_width: bool,
    /// Whether any pane in this column (inactive tabs included) holds a waiting agent.
    pub attention: bool,
}

/// One desktop on the canvas, as a reader sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopView {
    /// Stable desktop id (the group id, or a lone terminal id before migration).
    pub id: String,
    /// Whether `id` names a group/desktop record (versus a legacy lone terminal).
    pub group: bool,
    /// Name a person reads on the desktop's header, minimap tooltip, and Wall list.
    pub label: String,
    /// Bounding box in world coordinates (frame, header, and panes included).
    pub rect: Rect,
    /// Ordered columns inside this desktop, left to right.
    pub columns: Vec<DesktopColumnView>,
    /// Index of the active column within `columns` (`0` when `columns` is empty).
    pub active_column: usize,
    /// Total unhidden panes across all columns in this desktop.
    pub pane_count: usize,
    /// Whether the person has entered this desktop (`wall.desk.enter`).
    pub entered: bool,
    /// Whether the focused pane lives in this desktop.
    pub focused: bool,
    /// Whether any pane in this desktop holds a waiting agent.
    pub attention: bool,
}

impl DesktopView {
    /// Every unhidden pane id in this desktop, left to right by column and top to bottom
    /// within each column.
    pub fn panes(&self) -> impl Iterator<Item = &str> {
        self.columns
            .iter()
            .flat_map(|col| col.panes.iter().map(String::as_str))
    }
}

/// One horizontal row of desktops on the canvas (one row per host or custom row).
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopRowView {
    /// Stable row id (`host:`, `host:<name>`, `shells`, `row:<n>`).
    pub id: String,
    /// Human-readable row label shown on screen.
    pub label: String,
    /// Desktops on this row, left to right.
    pub desktops: Vec<DesktopView>,
}

/// Everything a minimap, overview, or Wall list needs: the rows of desktops, any
/// floating desktops off the rows, which desktop is entered, and the uncovered
/// camera viewport.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesktopsView {
    /// Rows of desktops, top to bottom.
    pub rows: Vec<DesktopRowView>,
    /// Desktops sitting off the rows (floated by a person, or all desktops while strips
    /// are off).
    pub floating: Vec<DesktopView>,
    /// Currently entered desktop id, if any.
    pub entered: Option<String>,
    /// Visible world rectangle beside the UI covers (`dock_edges`).
    pub viewport: Rect,
    /// Union of every desktop's rect and the viewport: the minimap's extent.
    pub bounds: Rect,
}

impl DesktopsView {
    /// Every desktop, rows first (top to bottom, left to right), then floating ones.
    pub fn desktops(&self) -> impl Iterator<Item = &DesktopView> {
        self.rows
            .iter()
            .flat_map(|r| r.desktops.iter())
            .chain(self.floating.iter())
    }

    /// Look up one desktop by id.
    pub fn find(&self, id: &str) -> Option<&DesktopView> {
        self.desktops().find(|d| d.id == id)
    }

    /// Whether there are no desktops on any row or floating.
    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(|r| r.desktops.is_empty()) && self.floating.is_empty()
    }

    /// Project down to the legacy [`crate::strips::StripsView`] representation.
    pub fn to_strips_view(&self) -> crate::strips::StripsView {
        let to_unit = |d: &DesktopView| crate::strips::UnitView {
            id: d.id.clone(),
            group: d.group,
            label: d.label.clone(),
            rect: d.rect,
            focused: d.focused,
            attention: d.attention,
        };
        crate::strips::StripsView {
            rows: self
                .rows
                .iter()
                .map(|r| crate::strips::RowView {
                    id: r.id.clone(),
                    label: r.label.clone(),
                    units: r.desktops.iter().map(to_unit).collect(),
                })
                .collect(),
            floating: self.floating.iter().map(to_unit).collect(),
            viewport: self.viewport,
            bounds: self.bounds,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Rect {
        Rect {
            min_x: x0,
            min_y: y0,
            max_x: x1,
            max_y: y1,
        }
    }

    #[test]
    fn desktops_view_iterates_in_row_then_floating_order_and_projects_strips_view() {
        let d1 = DesktopView {
            id: "g-1".into(),
            group: true,
            label: "team".into(),
            rect: rect(0.0, 100.0, 200.0, 200.0),
            columns: vec![
                DesktopColumnView {
                    rect: rect(4.0, 104.0, 98.0, 196.0),
                    panes: vec!["t1".into(), "t2".into()],
                    active_pane: 0,
                    active: true,
                    tabbed: false,
                    full_width: false,
                    attention: false,
                },
                DesktopColumnView {
                    rect: rect(102.0, 104.0, 196.0, 196.0),
                    panes: vec!["t3".into()],
                    active_pane: 0,
                    active: false,
                    tabbed: false,
                    full_width: false,
                    attention: true,
                },
            ],
            active_column: 0,
            pane_count: 3,
            entered: true,
            focused: true,
            attention: true,
        };
        let d2 = DesktopView {
            id: "g-2".into(),
            group: true,
            label: "shell".into(),
            rect: rect(0.0, 0.0, 100.0, 80.0),
            columns: vec![DesktopColumnView {
                rect: rect(0.0, 0.0, 100.0, 80.0),
                panes: vec!["t4".into()],
                active_pane: 0,
                active: true,
                tabbed: false,
                full_width: false,
                attention: false,
            }],
            active_column: 0,
            pane_count: 1,
            entered: false,
            focused: false,
            attention: false,
        };
        let view = DesktopsView {
            rows: vec![DesktopRowView {
                id: "host:".into(),
                label: "here".into(),
                desktops: vec![d1],
            }],
            floating: vec![d2],
            entered: Some("g-1".into()),
            viewport: rect(0.0, 0.0, 200.0, 200.0),
            bounds: rect(0.0, 0.0, 200.0, 200.0),
        };
        assert!(!view.is_empty());
        let ids: Vec<&str> = view.desktops().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["g-1", "g-2"]);
        let g1 = view.find("g-1").expect("g-1");
        let panes: Vec<&str> = g1.panes().collect();
        assert_eq!(panes, ["t1", "t2", "t3"]);

        let strips = view.to_strips_view();
        assert_eq!(strips.rows.len(), 1);
        assert_eq!(strips.rows[0].units[0].id, "g-1");
        assert!(strips.rows[0].units[0].attention);
        assert_eq!(strips.floating[0].id, "g-2");
    }
}
