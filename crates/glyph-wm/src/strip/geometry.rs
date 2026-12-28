//! Pane-height distribution, strip placement (2D & 3D), width measurement, and scroll view target
//! calculation for [`StripLayout`].

use super::*;

/// Zero-allocation stacked-pane height distribution for one column (optional skipped pane for
/// non-cloning drag previews).
#[derive(Clone, Copy)]
pub(super) struct PaneHeightLayout {
    work: f32,
    rest: f32,
    total_weight: f32,
    fixed: Option<(usize, f32)>,
    uniform_work: bool,
}

impl PaneHeightLayout {
    pub(super) fn for_column(col: &Column, work: f32, gap: f32, presets: &[f32]) -> Self {
        Self::for_panes(
            &col.panes,
            None,
            col.display == Display::Tabbed,
            work,
            gap,
            presets,
        )
    }

    pub(super) fn for_panes(
        panes: &[Pane],
        skip: Option<usize>,
        tabbed: bool,
        work: f32,
        gap: f32,
        presets: &[f32],
    ) -> Self {
        let n = panes.len().saturating_sub(usize::from(skip.is_some()));
        if n <= 1 || tabbed {
            return Self {
                work,
                rest: 0.0,
                total_weight: 1.0,
                fixed: None,
                uniform_work: true,
            };
        }
        let avail = (work - gap * (n - 1) as f32).max(MIN_SIZE * n as f32);
        let mut fixed = None;
        for (i, pane) in panes.iter().enumerate() {
            if skip == Some(i) {
                continue;
            }
            let set = match pane.height {
                PaneHeight::Fixed(h) => Some(h),
                PaneHeight::Preset(k) => presets.get(k).map(|p| share(work, gap, *p)),
                PaneHeight::Auto(_) => None,
            };
            if let Some(h) = set {
                let room = avail - MIN_SIZE * (n - 1) as f32;
                fixed = Some((i, h.clamp(MIN_SIZE, room.max(MIN_SIZE))));
                break;
            }
        }
        let taken = fixed.map_or(0.0, |(_, h)| h);
        let mut total_weight = 0.0_f32;
        for (i, pane) in panes.iter().enumerate() {
            if skip == Some(i) || fixed.is_some_and(|(fi, _)| fi == i) {
                continue;
            }
            total_weight += pane_auto_weight(pane);
        }
        let rest = (avail - taken).max(0.0);
        Self {
            work,
            rest,
            total_weight,
            fixed,
            uniform_work: false,
        }
    }

    #[inline]
    pub(super) fn height_at(self, orig_idx: usize, pane: &Pane) -> f32 {
        if self.uniform_work {
            return self.work;
        }
        if let Some((fi, h)) = self.fixed {
            if fi == orig_idx {
                return h;
            }
        }
        (self.rest * pane_auto_weight(pane) / self.total_weight.max(1e-6)).max(MIN_SIZE)
    }
}

/// Each pane's height down a stacked column of working height `work`: the one fixed (or preset)
/// pane takes its height (at most what the column has), the `Auto` panes share the rest by
/// weight. A second fixed or preset pane counts as `Auto(1.0)`. A lone pane takes the whole
/// column, and a tabbed column gives every tab the whole column.
pub(super) fn pane_heights(col: &Column, work: f32, gap: f32, presets: &[f32]) -> Vec<f32> {
    let layout = PaneHeightLayout::for_column(col, work, gap, presets);
    col.panes
        .iter()
        .enumerate()
        .map(|(i, pane)| layout.height_at(i, pane))
        .collect()
}

/// Emit one pane's front and back Z-stack layers into `out`.
///
/// - In 3D Perspective mode (`z_stack_step == Some(step)`) on a shown pane, back layers are
///   emitted back-to-front (`depth = len..=1`) at `origin.z - depth * step` with `shown = true`,
///   followed by the front layer at `origin.z` with `z_stack_depth = 0`.
/// - In Flat mode (`z_stack_step == None`) or for an inactive tab (`!front_shown`), the front
///   layer is emitted at `origin.z` (`shown = front_shown`, `z_stack_depth = 0`) followed by each
///   back layer compressed at `origin.z` with `shown = false` and `z_stack_depth = 1..=len`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper factoring shared tabbed/normal 3D Z-stack emission"
)]
fn emit_pane_3d(
    pane: &Pane,
    local_rect: Rect2D,
    workspace_origin: Vec3,
    front_shown: bool,
    tab_info: Option<(usize, usize)>,
    z_stack_step: Option<f32>,
    depth_of: &dyn Fn(WindowId) -> f32,
    out: &mut Vec<PlacedWindow>,
) {
    let base_x = workspace_origin.x + local_rect.x;
    let base_y = workspace_origin.y - local_rect.y;
    let base_z = workspace_origin.z;

    let push_layer =
        |out: &mut Vec<PlacedWindow>, id: WindowId, z: f32, shown: bool, z_stack_depth: u16| {
            let pose = Transform3D::from_translation(Vec3::new(base_x, base_y, z));
            let bounds =
                Bounds3D::volume(local_rect.width, local_rect.height, depth_of(id).max(0.0));
            out.push(PlacedWindow {
                id,
                local_rect,
                pose,
                bounds,
                clip: ClipBox::from_slab(pose, bounds),
                shown,
                tab_info,
                z_stack_depth,
            });
        };

    match z_stack_step {
        Some(step) if front_shown => {
            for (idx, &back_id) in pane.back.iter().enumerate().rev() {
                let k = idx + 1;
                let z = base_z - (k as f32) * step;
                push_layer(out, back_id, z, true, k as u16);
            }
            push_layer(out, pane.id, base_z, true, 0);
        }
        _ => {
            push_layer(out, pane.id, base_z, front_shown, 0);
            for (idx, &back_id) in pane.back.iter().enumerate() {
                let k = idx + 1;
                push_layer(out, back_id, base_z, false, k as u16);
            }
        }
    }
}

impl StripLayout {
    // --- geometry ---

    /// Each column's left edge and width (strip x) for a view `view_w` wide.
    #[must_use]
    pub fn column_spans(&self, view_w: f32, gap: f32, pad: f32) -> Vec<(f32, f32)> {
        let work = work_of(view_w, pad);
        let mut x = pad;
        self.columns
            .iter()
            .map(|col| {
                let w = column_width(col, work, gap);
                let span = (x, w);
                x += w + gap;
                span
            })
            .collect()
    }

    /// Every pane's rect in strip coordinates for a view of `view` (w, h), with whether it is
    /// drawn and its tab info: columns side by side from `pad`, `gap` apart; panes down each
    /// column. A tabbed column's inactive panes and any Z-stack back layers come back
    /// `shown: false` with their slot's rect (they take no room in flat 2D).
    #[must_use]
    pub fn place(&self, view: (f32, f32), gap: f32, pad: f32) -> Vec<PlacedPane> {
        let work_w = work_of(view.0, pad);
        let work_h = work_of(view.1, pad);
        let win_count: usize = self
            .columns
            .iter()
            .flat_map(|c| c.panes.iter())
            .map(|p| 1 + p.back.len())
            .sum();
        let mut out = Vec::with_capacity(win_count);
        let mut x = pad;
        for col in &self.columns {
            let w = column_width(col, work_w, gap);
            if col.display == Display::Tabbed {
                let rect = Rect2D::new(x, pad, w, work_h);
                let tabs = Some((col.active, col.panes.len()));
                for (i, pane) in col.panes.iter().enumerate() {
                    out.push(PlacedPane {
                        id: pane.id,
                        rect,
                        shown: i == col.active,
                        tab_info: tabs,
                    });
                    for &back_id in &pane.back {
                        out.push(PlacedPane {
                            id: back_id,
                            rect,
                            shown: false,
                            tab_info: tabs,
                        });
                    }
                }
            } else {
                let heights = PaneHeightLayout::for_column(col, work_h, gap, &self.height_presets);
                let mut y = pad;
                for (i, pane) in col.panes.iter().enumerate() {
                    let h = heights.height_at(i, pane);
                    let rect = Rect2D::new(x, y, w, h);
                    out.push(PlacedPane {
                        id: pane.id,
                        rect,
                        shown: true,
                        tab_info: None,
                    });
                    for &back_id in &pane.back {
                        out.push(PlacedPane {
                            id: back_id,
                            rect,
                            shown: false,
                            tab_info: None,
                        });
                    }
                    y += h + gap;
                }
            }
            x += w + gap;
        }
        out
    }

    /// Place every pane directly into `out` as 3D [`PlacedWindow`]s anchored at `workspace_origin`.
    pub(super) fn place_3d_into(
        &self,
        input: LayoutInput,
        workspace_origin: Vec3,
        depth_of: &dyn Fn(WindowId) -> f32,
        out: &mut Vec<PlacedWindow>,
    ) {
        let work_w = work_of(input.working_area.width, input.pad);
        let work_h = work_of(input.working_area.height, input.pad);
        let gap = input.gap;
        let pad = input.pad;
        let mut x = pad;
        for col in &self.columns {
            let w = column_width(col, work_w, gap);
            if col.display == Display::Tabbed {
                let local_rect = Rect2D::new(x, pad, w, work_h);
                let tabs = Some((col.active, col.panes.len()));
                for (i, pane) in col.panes.iter().enumerate() {
                    emit_pane_3d(
                        pane,
                        local_rect,
                        workspace_origin,
                        i == col.active,
                        tabs,
                        input.z_stack_step,
                        depth_of,
                        out,
                    );
                }
            } else {
                let heights = PaneHeightLayout::for_column(col, work_h, gap, &self.height_presets);
                let mut y = pad;
                for (i, pane) in col.panes.iter().enumerate() {
                    let h = heights.height_at(i, pane);
                    let local_rect = Rect2D::new(x, y, w, h);
                    emit_pane_3d(
                        pane,
                        local_rect,
                        workspace_origin,
                        true,
                        None,
                        input.z_stack_step,
                        depth_of,
                        out,
                    );
                    y += h + gap;
                }
            }
            x += w + gap;
        }
    }

    /// The strip's whole width: every column, the gaps between, and `pad` at each end.
    #[must_use]
    pub fn strip_width(&self, view_w: f32, gap: f32, pad: f32) -> f32 {
        if self.columns.is_empty() {
            return 2.0 * pad;
        }
        let work = work_of(view_w, pad);
        let mut x = pad;
        let mut last_end = pad;
        for col in &self.columns {
            let w = column_width(col, work, gap);
            last_end = x + w;
            x += w + gap;
        }
        last_end + pad
    }

    /// Where the view's left edge goes (strip x) to show the active column by `centering`, from
    /// the view's left edge `now`.
    ///
    /// Fit: a column as wide as the view (with `pad`) or wider is left-aligned; a narrower one
    /// already in view (`min(pad, slack / 2)` clear of the edges) leaves the view where it is
    /// (clamped within `[0, max_offset]` so closing or moving columns never leaves stale overhang),
    /// else the nearer edge is brought into view. Centring puts the column in the middle.
    /// [`Centering::OnOverflow`] fits when the column focus came from ([`Self::came_from`]) and
    /// the active one both fit in the view, else centres clamped within `[0, max_offset]`.
    #[must_use]
    pub fn view_x_target(
        &self,
        view_w: f32,
        gap: f32,
        pad: f32,
        centering: Centering,
        now: f32,
    ) -> f32 {
        if self.active >= self.columns.len() {
            return 0.0;
        }
        let work = work_of(view_w, pad);
        let mut x_cur = pad;
        let mut active_span = (0.0_f32, 0.0_f32);
        let mut came_from_span = None;
        let mut last_end = pad;
        for (i, col) in self.columns.iter().enumerate() {
            let w = column_width(col, work, gap);
            if i == self.active {
                active_span = (x_cur, w);
            }
            if self.came_from == Some(i) && i != self.active {
                came_from_span = Some((x_cur, w));
            }
            last_end = x_cur + w;
            x_cur += w + gap;
        }
        let (x, w) = active_span;
        let strip_w = last_end + pad;
        let max_offset = (strip_w - view_w).max(0.0);
        if w + 2.0 * pad >= view_w {
            return (x - pad).clamp(0.0, max_offset);
        }
        let margin = pad.min((view_w - w) / 2.0);
        let centre = x + w / 2.0 - view_w / 2.0;
        let clamped_now = now.clamp(0.0, max_offset);
        let fit = || {
            if x - margin >= clamped_now - VIEW_FIT_EPS
                && x + w + margin <= clamped_now + view_w + VIEW_FIT_EPS
            {
                clamped_now
            } else if x < clamped_now {
                (x - margin).clamp(0.0, max_offset)
            } else {
                (x + w + margin - view_w).clamp(0.0, max_offset)
            }
        };
        match centering {
            Centering::Never => fit(),
            Centering::Always => centre,
            Centering::OnOverflow => {
                let both_fit = came_from_span.is_none_or(|(cx, cw)| {
                    let left = cx.min(x);
                    let right = (cx + cw).max(x + w);
                    right - left + 2.0 * margin <= view_w + VIEW_FIT_EPS
                });
                if both_fit {
                    fit()
                } else {
                    centre.clamp(0.0, max_offset)
                }
            }
        }
    }
}
