//! Structural column/pane edits and focus navigation for [`StripLayout`].

use super::*;

impl StripLayout {
    // --- edits ---

    /// A new column of `id` at `width`, at index `at` (default: right of the active column);
    /// `activate` makes it the active column (remembering the one it was opened from). Its
    /// index.
    pub fn add_column(
        &mut self,
        id: WindowId,
        width: ColumnWidth,
        at: Option<usize>,
        activate: bool,
    ) -> usize {
        let len = self.columns.len();
        let idx = at
            .unwrap_or(if len == 0 { 0 } else { self.active + 1 })
            .min(len);
        self.columns.insert(idx, Column::of(id, width));
        if len == 0 {
            self.active = 0;
            self.prev_on_removal = None;
            self.came_from = None;
        } else if activate {
            let from = if self.active >= idx {
                self.active + 1
            } else {
                self.active
            };
            self.prev_on_removal = Some(from);
            self.came_from = Some(from);
            self.active = idx;
        } else if !activate {
            if idx <= self.active {
                self.active += 1;
            }
            if let Some(prev) = &mut self.prev_on_removal {
                if idx <= *prev {
                    *prev += 1;
                }
            }
            if let Some(cf) = &mut self.came_from {
                if idx <= *cf {
                    *cf += 1;
                }
            }
        }
        idx
    }

    /// `id` into column `column` at pane index `at` (default: the end); `activate` makes it the
    /// column's active pane and the column the active one. With no such column, a new column at
    /// the end.
    pub fn add_pane(&mut self, column: usize, at: Option<usize>, id: WindowId, activate: bool) {
        if column >= self.columns.len() {
            self.add_column(id, self.default_width, Some(self.columns.len()), activate);
            return;
        }
        let col = &mut self.columns[column];
        let at = at.unwrap_or(col.panes.len()).min(col.panes.len());
        col.panes.insert(at, Pane::new(id, PaneHeight::Auto(1.0)));
        if activate {
            col.active = at;
            self.set_active(column);
        } else if at <= col.active && col.panes.len() > 1 {
            col.active += 1;
        }
    }

    /// Take `id` out; a column left empty goes. Whether it was here.
    ///
    /// When `id` belongs to a multi-layer pane Z-stack, removing a back layer leaves the pane and
    /// column intact, and removing the front layer promotes `back[0]` to `pane.id` in place. Only
    /// when `pane.back` is empty is the pane (and an emptied column) removed.
    ///
    /// When a pane is removed, the column's next pane becomes active (the previous one when it was
    /// the last). An active column that goes gives way to the column it was opened from, else to
    /// the one now at its index (its right neighbour), else to its left neighbour.
    pub fn remove(&mut self, id: WindowId) -> bool {
        let Some((c, p, depth)) = self.find_depth(id) else {
            return false;
        };
        let col = &mut self.columns[c];
        let pane = &mut col.panes[p];
        if depth > 0 {
            pane.back.remove(depth - 1);
            return true;
        }
        if !pane.back.is_empty() {
            pane.id = pane.back.remove(0);
            return true;
        }
        col.panes.remove(p);
        if !col.panes.is_empty() {
            if p < col.active || col.active >= col.panes.len() {
                col.active = col.active.saturating_sub(1);
            }
            if col.panes.len() == 1 {
                col.panes[0].height = PaneHeight::Auto(1.0);
            }
            return true;
        }
        let removed_col = self.columns.remove(c);
        // Record surviving peers of a vertical-split group BEFORE rebalancing dissolves it so
        // closing a split column keeps focus inside its split group instead of jumping out onto
        // an off-screen right neighbor.
        let (split_peers, split_peer_focus) = if let Some(group) = removed_col.split_group {
            let peers: Vec<usize> = self
                .columns
                .iter()
                .enumerate()
                .filter_map(|(i, col)| {
                    col.split_group
                        .filter(|g| g.group_id == group.group_id)
                        .map(|_| i)
                })
                .collect();
            let nearest_peer = peers
                .iter()
                .copied()
                .rev()
                .find(|&i| i < c)
                .or_else(|| peers.iter().copied().find(|&i| i >= c));
            self.rebalance_split_group_after_removal(group);
            (peers, nearest_peer)
        } else {
            (Vec::new(), None)
        };
        // Option A reflow: closing any column expands remaining under-filled columns
        // proportionally to 100% of usable width (1 survivor -> 100%, zero orphaned halves).
        self.reflow_proportions_to_fill();
        let prev = self.prev_on_removal.take();
        self.came_from = None;
        if self.columns.is_empty() {
            self.active = 0;
        } else if c == self.active {
            let prev_target = prev
                .filter(|&p| p != c)
                .map(|p| if p > c { p - 1 } else { p })
                .filter(|&t| t < self.columns.len());
            self.active = if let Some(peer) = split_peer_focus {
                prev_target
                    .filter(|t| split_peers.contains(t))
                    .unwrap_or(peer)
            } else {
                prev_target.unwrap_or_else(|| c.min(self.columns.len() - 1))
            };
        } else {
            if c < self.active {
                self.active -= 1;
            }
            self.prev_on_removal = match prev {
                Some(p) if p == c => None,
                Some(p) if p > c && p - 1 < self.columns.len() => Some(p - 1),
                Some(p) if p < self.columns.len() => Some(p),
                _ => None,
            };
        }
        true
    }

    /// The active pane alone in its column joins the end of the column on `side`; one of several
    /// leaves as a new column on `side` of its own, at its column's width. The pane stays active
    /// either way. Whether anything moved.
    pub fn consume_or_expel(&mut self, side: Side) -> bool {
        let c = self.active;
        let Some(col) = self.columns.get(c) else {
            return false;
        };
        if col.panes.len() == 1 {
            let target = match side {
                Side::Left if c > 0 => c - 1,
                Side::Right if c + 1 < self.columns.len() => c + 1,
                _ => return false,
            };
            self.dissolve_column_split_group(c);
            self.dissolve_column_split_group(target);
            let removed_w = self.columns[c].width;
            let removed_fw = self.columns[c].full_width;
            let mut pane = self.columns.remove(c).panes.remove(0);
            pane.height = PaneHeight::Auto(1.0);
            let target = if target > c { target - 1 } else { target };
            let into_w = self.columns[target].width;
            let into_fw = self.columns[target].full_width;
            if let (false, false, ColumnWidth::Proportion(pc), ColumnWidth::Proportion(pt)) =
                (removed_fw, into_fw, removed_w, into_w)
            {
                let combined = (pc + pt).min(1.0);
                let preset = self.match_width_preset(combined);
                let into = &mut self.columns[target];
                into.width = ColumnWidth::Proportion(combined);
                into.preset = preset;
            }
            let into = &mut self.columns[target];
            into.split_group = None;
            into.panes.push(pane);
            into.active = into.panes.len() - 1;
            self.active = target;
            self.prev_on_removal = None;
            self.came_from = None;
            self.reflow_proportions_to_fill();
            return true;
        }
        self.dissolve_column_split_group(c);
        let col_w = self.columns[c].width;
        let split = self.split_expelled_column_width(c);
        let new_width = split
            .map(|(p, _)| ColumnWidth::Proportion(p))
            .unwrap_or(col_w);
        let new_preset = split.and_then(|(_, preset)| preset);
        let p = self.columns[c].active;
        let col = &mut self.columns[c];
        col.split_group = None;
        if let Some((sp, _)) = split {
            col.width = ColumnWidth::Proportion(sp);
            col.full_width = false;
            col.preset = new_preset;
        }
        let pane = col.panes.remove(p);
        if col.active >= col.panes.len() {
            col.active = col.panes.len() - 1;
        }
        if col.panes.len() == 1 {
            col.panes[0].height = PaneHeight::Auto(1.0);
        }
        let at = match side {
            Side::Left => c,
            Side::Right => c + 1,
        };
        let mut added = Column::from_pane(pane, new_width);
        added.preset = new_preset;
        self.columns.insert(at, added);
        self.active = at;
        self.prev_on_removal = None;
        self.came_from = None;
        true
    }

    /// Pivot-rotate the active tiled window on `side` (`Mod+[` / `Mod+]`).
    ///
    /// - Alone in column `c` with a neighbor on `side`: stacks vertically into that neighbor
    ///   (`Side::Left`: appended below `[A | W] -> [A / W]`; `Side::Right`: inserted on top
    ///   `[W | B] -> [W / B]`), combining widths to fill 100%.
    /// - Stacked in a multi-pane column `c`: pivots out to a new column immediately on `side`
    ///   (`[A / W] -> [W | A]` on `Left`; `[W / B] -> [B | W]` on `Right`), dividing width cleanly.
    /// - Alone at the outer edge on `side`: returns [`PivotOutcome::AtEdge`] so [`crate::WmState`]
    ///   can move the window into the adjacent grid viewport.
    pub fn pivot_window(&mut self, side: Side, input: LayoutInput) -> PivotOutcome {
        let c = self.active;
        let Some(col) = self.columns.get(c) else {
            return PivotOutcome::NoOp;
        };
        if col.panes.len() == 1 {
            let target = match side {
                Side::Left if c > 0 => c - 1,
                Side::Right if c + 1 < self.columns.len() => c + 1,
                _ => return PivotOutcome::AtEdge(side),
            };
            self.dissolve_column_split_group(c);
            self.dissolve_column_split_group(target);
            let w_c = self.columns[c].width;
            let fw_c = self.columns[c].full_width;
            let w_t = self.columns[target].width;
            let fw_t = self.columns[target].full_width;
            let mut pane = self.columns.remove(c).panes.remove(0);
            pane.height = PaneHeight::Auto(1.0);
            let target = if target > c { target - 1 } else { target };
            let into = &mut self.columns[target];
            into.split_group = None;
            into.display = Display::Normal;
            if into.panes.len() == 1 {
                into.panes[0].height = PaneHeight::Auto(1.0);
            }
            match side {
                Side::Left => {
                    into.panes.push(pane);
                    into.active = into.panes.len() - 1;
                }
                Side::Right => {
                    into.panes.insert(0, pane);
                    into.active = 0;
                }
            }
            if let (false, false, ColumnWidth::Proportion(pc), ColumnWidth::Proportion(pt)) =
                (fw_c, fw_t, w_c, w_t)
            {
                let combined = (pc + pt).min(1.0);
                let preset = self.match_width_preset(combined);
                let into = &mut self.columns[target];
                into.width = ColumnWidth::Proportion(combined);
                into.preset = preset;
            }
            self.active = target;
            self.prev_on_removal = None;
            self.came_from = None;
            self.reflow_to_fill(input);
            return PivotOutcome::Pivoted;
        }

        // Stacked in multi-window column `c`: expel active pane to a new column on `side`.
        self.dissolve_column_split_group(c);
        let work = work_of(input.working_area.width, input.pad);
        let cur_prop = if self.columns[c].full_width {
            1.0
        } else {
            match self.columns[c].width {
                ColumnWidth::Proportion(pr) => pr,
                ColumnWidth::Fixed(px) => (px + input.gap) / (work + input.gap),
            }
        };
        let p = self.columns[c].active;
        let pane = self.columns[c].panes.remove(p);
        if self.columns[c].active >= self.columns[c].panes.len() {
            self.columns[c].active = self.columns[c].panes.len() - 1;
        }
        if self.columns[c].panes.len() == 1 {
            self.columns[c].panes[0].height = PaneHeight::Auto(1.0);
            self.columns[c].display = Display::Normal;
        }
        let at = match side {
            Side::Left => c,
            Side::Right => c + 1,
        };
        let half_prop = cur_prop * 0.5;
        if share(work, input.gap, half_prop) >= MIN_SPLIT_COL_PX {
            let preset = self.match_width_preset(half_prop);
            let half_w = ColumnWidth::Proportion(half_prop);
            let rem = &mut self.columns[c];
            rem.width = half_w;
            rem.full_width = false;
            rem.preset = preset;
            rem.split_group = None;
            let mut added = Column::from_pane(pane, half_w);
            added.preset = preset;
            self.columns.insert(at, added);
        } else {
            let next_count = self.columns.len() + 1;
            let eq_prop = 1.0 / next_count as f32;
            if share(work, input.gap, eq_prop) >= MIN_SPLIT_COL_PX {
                let preset = self.match_width_preset(eq_prop);
                let eq_w = ColumnWidth::Proportion(eq_prop);
                let mut added = Column::from_pane(pane, eq_w);
                added.preset = preset;
                self.columns.insert(at, added);
                for col in &mut self.columns {
                    col.width = eq_w;
                    col.full_width = false;
                    col.preset = preset;
                    col.split_group = None;
                }
            } else {
                let floor_w = ColumnWidth::Fixed(MIN_SPLIT_COL_PX.min(work));
                self.columns.insert(at, Column::from_pane(pane, floor_w));
            }
        }
        self.active = at;
        self.prev_on_removal = None;
        self.came_from = None;
        PivotOutcome::Pivoted
    }

    /// The right neighbour's first pane joins the end of the active column (the neighbour goes
    /// when that was its last). The active pane stays active. Whether anything moved.
    #[cfg(test)]
    pub(crate) fn consume_into_column(&mut self) -> bool {
        let c = self.active;
        if c + 1 >= self.columns.len() {
            return false;
        }
        let right = &mut self.columns[c + 1];
        right.split_group = None;
        let mut pane = right.panes.remove(0);
        if right.panes.is_empty() {
            let removed = c + 1;
            self.columns.remove(removed);
            self.came_from = None;
            self.prev_on_removal = match self.prev_on_removal {
                Some(p) if p == removed => None,
                Some(p) if p > removed => Some(p - 1),
                other => other,
            };
        } else if right.active > 0 {
            right.active -= 1;
        }
        pane.height = PaneHeight::Auto(1.0);
        self.columns[c].split_group = None;
        self.columns[c].panes.push(pane);
        true
    }

    /// The active column's last pane leaves as a new column right of it, at its width. The active
    /// column stays active. Whether anything moved.
    #[cfg(test)]
    pub(crate) fn expel_from_column(&mut self) -> bool {
        let c = self.active;
        let Some(col) = self.columns.get_mut(c) else {
            return false;
        };
        if col.panes.len() < 2 {
            return false;
        }
        col.split_group = None;
        let Some(pane) = col.panes.pop() else {
            return false;
        };
        if col.active >= col.panes.len() {
            col.active = col.panes.len() - 1;
        }
        let width = col.width;
        let inserted = c + 1;
        self.columns
            .insert(inserted, Column::from_pane(pane, width));
        self.came_from = None;
        if let Some(p) = &mut self.prev_on_removal {
            if inserted <= *p {
                *p += 1;
            }
        }
        true
    }

    /// The active column one place to `side`; at the end, nothing (no wrap). Whether it moved.
    pub fn move_column(&mut self, side: Side) -> bool {
        let c = self.active;
        let to = match side {
            Side::Left if c > 0 => c - 1,
            Side::Right if c + 1 < self.columns.len() => c + 1,
            _ => return false,
        };
        self.dissolve_column_split_group(c);
        self.dissolve_column_split_group(to);
        self.columns.swap(c, to);
        self.active = to;
        self.prev_on_removal = None;
        self.came_from = None;
        true
    }

    /// The active column to index `to` (clamped to the last).
    #[cfg(test)]
    pub(crate) fn move_column_to(&mut self, to: usize) {
        if self.columns.is_empty() {
            return;
        }
        let to = to.min(self.columns.len() - 1);
        let mut col = self.columns.remove(self.active);
        col.split_group = None;
        self.columns.insert(to, col);
        self.active = to;
        self.prev_on_removal = None;
        self.came_from = None;
    }

    /// The active pane one place up (`up`) or down in its column; at the end, nothing. Whether it
    /// moved.
    pub fn move_pane(&mut self, up: bool) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        let p = col.active;
        let to = if up && p > 0 {
            p - 1
        } else if !up && p + 1 < col.panes.len() {
            p + 1
        } else {
            return false;
        };
        col.panes.swap(p, to);
        col.active = to;
        true
    }

    /// `id` in at `at`, and active: a new column (at the default width) or into a column.
    pub fn insert_at(&mut self, id: WindowId, at: InsertPosition) {
        match at {
            InsertPosition::NewColumn(i) => {
                self.add_column(id, self.default_width, Some(i), true);
            }
            InsertPosition::InColumn { column, pane } => {
                self.add_pane(column, Some(pane), id, true);
            }
        }
    }

    // --- focus ---

    /// The column on `side` becomes active; at the end, nothing. Whether it moved.
    pub fn focus_column(&mut self, side: Side) -> bool {
        let to = match side {
            Side::Left if self.active > 0 => self.active - 1,
            Side::Right if self.active + 1 < self.columns.len() => self.active + 1,
            _ => return false,
        };
        self.set_active(to);
        true
    }

    /// The first column becomes active.
    pub fn focus_column_first(&mut self) {
        self.set_active(0);
    }

    /// The last column becomes active.
    pub fn focus_column_last(&mut self) {
        self.set_active(self.columns.len().saturating_sub(1));
    }

    /// The pane above (`up`) or below in the active column (the neighbouring tab, tabbed); at the
    /// column's end, nothing (the WM crosses to the workspace above or below). Whether it moved.
    pub fn focus_pane(&mut self, up: bool) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        if up && col.active > 0 {
            col.active -= 1;
        } else if !up && col.active + 1 < col.panes.len() {
            col.active += 1;
        } else {
            return false;
        }
        true
    }

    /// `id` and its column active. If `id` is in its pane's Z-stack `back`, promotes `id` to
    /// `pane.id` (pushing the previous front into `pane.back[0]`). Whether it is here.
    pub fn focus(&mut self, id: WindowId) -> bool {
        let Some((c, p, depth)) = self.find_depth(id) else {
            return false;
        };
        if depth > 0 {
            let pane = &mut self.columns[c].panes[p];
            let promoted = pane.back.remove(depth - 1);
            let old_front = std::mem::replace(&mut pane.id, promoted);
            pane.back.insert(0, old_front);
        }
        self.set_active(c);
        self.columns[c].active = p;
        true
    }

    // --- pane Z-stacks ---

    /// Ordered Z-stack layers `[front, ..back]` for the pane containing `id`, or `[id]` if absent.
    #[must_use]
    pub fn z_stack_siblings(&self, id: WindowId) -> Vec<WindowId> {
        let Some((c, p)) = self.find(id) else {
            return vec![id];
        };
        self.columns[c].panes[p].iter_layers().collect()
    }

    /// Front window of the pane containing `id`, or `None` if `id` is not in this strip.
    #[must_use]
    pub fn z_stack_front_of(&self, id: WindowId) -> Option<WindowId> {
        let (c, p) = self.find(id)?;
        Some(self.columns[c].panes[p].id)
    }

    /// Insert a new window `layer` (not already in this strip) into `target`'s pane Z-stack.
    ///
    /// When `promote` is `true`, `layer` becomes `pane.id` (previous front pushed into
    /// `pane.back[0]`) and its column/pane becomes active. Otherwise `layer` is appended to
    /// `pane.back`, preserving insertion order `[front, layer1, layer2, ...]`.
    pub fn insert_z_stack_layer(
        &mut self,
        target: WindowId,
        layer: WindowId,
        promote: bool,
    ) -> bool {
        if target == layer || self.find(layer).is_some() {
            return false;
        }
        let Some((c, p)) = self.find(target) else {
            return false;
        };
        let pane = &mut self.columns[c].panes[p];
        if promote {
            let old_front = std::mem::replace(&mut pane.id, layer);
            pane.back.insert(0, old_front);
            self.set_active(c);
            self.columns[c].active = p;
        } else {
            pane.back.push(layer);
        }
        true
    }

    /// Rotate the active pane's Z-stack `[front, ..back]` forward (`true`: `back[0]` becomes
    /// front, old front moves to end of `back`) or backward (`false`: `back.last` becomes front,
    /// old front moves to `back[0]`), returning the new front window when the pane has `>= 2`
    /// layers.
    pub fn cycle_z_stack(&mut self, forward: bool) -> Option<WindowId> {
        let col = self.columns.get_mut(self.active)?;
        let pane = col.panes.get_mut(col.active)?;
        if pane.back.is_empty() {
            return None;
        }
        if forward {
            let next = pane.back.remove(0);
            let old_front = std::mem::replace(&mut pane.id, next);
            pane.back.push(old_front);
        } else {
            let prev = pane.back.pop()?;
            let old_front = std::mem::replace(&mut pane.id, prev);
            pane.back.insert(0, old_front);
        }
        Some(pane.id)
    }

    /// Promote `id` from its pane's `back` stack to front (pushing previous `pane.id` into
    /// `pane.back[0]`) and focus its column/pane. If `id` is already front, focuses its
    /// column/pane and returns `true`.
    pub fn promote_z_stack_layer(&mut self, id: WindowId) -> bool {
        self.focus(id)
    }

    /// Reorder the active pane's front layer one step deeper (`forward: true`: swap with
    /// `back[0]`) or wrap-swap with the deepest layer (`forward: false`: swap with `back.last`).
    /// Returns `true` when the active pane has at least one back layer.
    pub fn swap_z_stack_layer(&mut self, forward: bool) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        let Some(pane) = col.panes.get_mut(col.active) else {
            return false;
        };
        let Some(partner) = (if forward {
            pane.back.first_mut()
        } else {
            pane.back.last_mut()
        }) else {
            return false;
        };
        std::mem::swap(&mut pane.id, partner);
        true
    }

    /// Pop `layer` out of its pane's Z-stack (requiring `>= 2` layers so at least one remains in
    /// the slot) and insert it as a new column immediately right of that pane's column, fitting
    /// both nicely in view and activating `layer`.
    pub fn pop_out_z_stack(
        &mut self,
        layer: WindowId,
        input: LayoutInput,
        view_offset: f32,
    ) -> bool {
        let Some((c, p, depth)) = self.find_depth(layer) else {
            return false;
        };
        if self.columns[c].panes[p].back.is_empty() {
            return false;
        }
        let pane = &mut self.columns[c].panes[p];
        if depth == 0 {
            pane.id = pane.back.remove(0);
        } else {
            pane.back.remove(depth - 1);
        }
        self.insert_column_into_viewport(layer, Some(c), Some(c + 1), input, view_offset, true);
        true
    }

    /// Move an existing window `layer` from another pane into `target`'s pane Z-stack.
    ///
    /// Returns `false` if `target == layer`, either window is missing, both are already in the
    /// same pane, or `layer` is the front of a pane with its own non-empty `back` stack.
    pub fn attach_to_z_stack(&mut self, target: WindowId, layer: WindowId, promote: bool) -> bool {
        if target == layer {
            return false;
        }
        let Some((tc, tp)) = self.find(target) else {
            return false;
        };
        let Some((lc, lp, l_depth)) = self.find_depth(layer) else {
            return false;
        };
        if (tc, tp) == (lc, lp) {
            return false;
        }
        if l_depth == 0 && !self.columns[lc].panes[lp].back.is_empty() {
            return false;
        }
        if !self.remove(layer) {
            return false;
        }
        self.insert_z_stack_layer(target, layer, promote)
    }
}
