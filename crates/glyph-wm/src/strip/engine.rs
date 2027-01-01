//! [`LayoutEngine`] implementation and state snapshot sanitization for [`StripLayout`].

use super::geometry::pane_heights;
use super::*;

impl LayoutEngine for StripLayout {
    fn mode(&self) -> LayoutMode {
        LayoutMode::Strip
    }

    fn insert_window(&mut self, id: WindowId, near: Option<WindowId>, activate: bool) {
        if self.find(id).is_some() {
            if activate {
                self.focus(id);
            }
            return;
        }
        let width = if self.columns.is_empty() {
            ColumnWidth::Proportion(1.0)
        } else {
            self.default_width
        };
        let at = near.and_then(|n| self.find(n)).map(|(c, _)| c + 1);
        self.add_column(id, width, at, activate);
    }

    fn insert_split_window(
        &mut self,
        id: WindowId,
        near: Option<WindowId>,
        split: SplitPlacement,
        input: LayoutInput,
        current_view_offset: f32,
        activate: bool,
    ) {
        if self.find(id).is_some() {
            if activate {
                self.focus(id);
            }
            return;
        }
        match split {
            SplitPlacement::Default | SplitPlacement::Vertical => {
                let target_col = near
                    .and_then(|n| self.find(n))
                    .map(|(c, _)| c)
                    .or_else(|| (!self.columns.is_empty()).then_some(self.active));
                let insert_at = target_col.map(|c| c + 1);
                self.insert_column_into_viewport(
                    id,
                    target_col,
                    insert_at,
                    input,
                    current_view_offset,
                    activate,
                );
            }
            SplitPlacement::Horizontal => {
                let target = near.and_then(|n| self.find(n)).or_else(|| {
                    self.columns
                        .get(self.active)
                        .map(|col| (self.active, col.active))
                });
                let Some((c, p)) = target else {
                    let idx = self.add_column(id, ColumnWidth::Proportion(1.0), Some(0), activate);
                    self.columns[idx].preset = self.match_width_preset(1.0);
                    return;
                };
                if self.columns[c].display == Display::Tabbed {
                    self.columns[c].display = Display::Normal;
                }
                let work_h = work_of(input.working_area.height, input.pad);
                let reset_focused_height = if self.columns[c].panes.len() == 1 {
                    true
                } else {
                    let heights =
                        pane_heights(&self.columns[c], work_h, input.gap, &self.height_presets);
                    !matches!(self.columns[c].panes[p].height, PaneHeight::Auto(_))
                        && heights.get(p).copied().unwrap_or(0.0) >= work_h * 0.85
                };
                if reset_focused_height {
                    self.columns[c].panes[p].height = PaneHeight::Auto(1.0);
                }
                self.add_pane(c, Some(p + 1), id, activate);
            }
        }
    }

    fn insert_at_edge(
        &mut self,
        id: WindowId,
        edge: Side,
        input: LayoutInput,
        current_view_offset: f32,
        activate: bool,
    ) {
        if self.columns.is_empty() {
            self.insert_column_into_viewport(
                id,
                None,
                Some(0),
                input,
                current_view_offset,
                activate,
            );
            return;
        }
        let (anchor, at) = match edge {
            Side::Left => (0, 0),
            Side::Right => (self.columns.len() - 1, self.columns.len()),
        };
        self.insert_column_into_viewport(
            id,
            Some(anchor),
            Some(at),
            input,
            current_view_offset,
            activate,
        );
    }

    fn insert_column_at_x(
        &mut self,
        id: WindowId,
        strip_center_x: f32,
        input: LayoutInput,
        current_view_offset: f32,
        activate: bool,
    ) {
        if self.find(id).is_some() {
            if activate {
                self.focus(id);
            }
            return;
        }
        if self.columns.is_empty() {
            self.insert_column_into_viewport(
                id,
                None,
                Some(0),
                input,
                current_view_offset,
                activate,
            );
            return;
        }
        let view_w = input.working_area.width;
        let spans = self.column_spans(view_w, input.gap, input.pad);
        let slot = if strip_center_x.is_finite() {
            spans
                .iter()
                .position(|&(x, w)| strip_center_x < x + w * 0.5)
                .unwrap_or(self.columns.len())
        } else {
            self.columns.len()
        };
        let view_left = current_view_offset - VIEW_FIT_EPS;
        let view_right = current_view_offset + view_w + VIEW_FIT_EPS;
        let is_visible = |idx: usize| {
            spans.get(idx).is_some_and(|&(x, w)| {
                let cx = x + w * 0.5;
                cx >= view_left && cx <= view_right
            })
        };
        let anchor = if slot < spans.len() && is_visible(slot) {
            slot
        } else if slot > 0 && is_visible(slot - 1) {
            slot - 1
        } else {
            slot.min(self.columns.len() - 1)
        };
        self.insert_column_into_viewport(
            id,
            Some(anchor),
            Some(slot),
            input,
            current_view_offset,
            activate,
        );
    }

    fn remove_window(&mut self, id: WindowId) -> bool {
        self.remove(id)
    }

    fn reflow_to_fill(&mut self, input: LayoutInput) {
        StripLayout::reflow_to_fill(self, input);
    }

    fn focus_window(&mut self, id: WindowId) -> bool {
        self.focus(id)
    }

    fn active_window(&self) -> Option<WindowId> {
        self.active_pane()
    }

    fn focus_dir(&mut self, dir: Direction) -> FocusResult {
        if self.columns.is_empty() {
            return FocusResult::Empty;
        }
        let moved = match dir {
            Direction::Left => self.focus_column(Side::Left),
            Direction::Right => self.focus_column(Side::Right),
            Direction::Up => self.focus_pane(true),
            Direction::Down => self.focus_pane(false),
        };
        match (moved, self.active_pane()) {
            (true, Some(id)) => FocusResult::Moved(id),
            _ => FocusResult::AtEdge(dir),
        }
    }

    fn focus_first(&mut self) -> Option<WindowId> {
        if self.columns.is_empty() {
            return None;
        }
        self.focus_column_first();
        self.active_pane()
    }

    fn focus_last(&mut self) -> Option<WindowId> {
        if self.columns.is_empty() {
            return None;
        }
        self.focus_column_last();
        self.active_pane()
    }

    fn move_dir(&mut self, dir: Direction) -> bool {
        match dir {
            Direction::Left => self.move_column(Side::Left),
            Direction::Right => self.move_column(Side::Right),
            Direction::Up => self.move_pane(true),
            Direction::Down => self.move_pane(false),
        }
    }

    fn consume_or_expel(&mut self, side: Side) -> bool {
        Self::consume_or_expel(self, side)
    }

    fn pivot_window(&mut self, side: Side, input: LayoutInput) -> PivotOutcome {
        Self::pivot_window(self, side, input)
    }

    fn resize_column_seam(&mut self, left_col: usize, delta_px: f32, input: LayoutInput) -> bool {
        Self::resize_column_seam(self, left_col, delta_px, input)
    }

    fn resize_stack_seam(
        &mut self,
        col: usize,
        top_idx: usize,
        delta_px: f32,
        input: LayoutInput,
    ) -> bool {
        Self::resize_stack_seam(self, col, top_idx, delta_px, input)
    }

    fn column_seam_windows(&self, left_col: usize) -> Vec<WindowId> {
        Self::column_seam_windows(self, left_col)
    }

    fn stack_seam_windows(&self, col: usize, top_idx: usize) -> Vec<WindowId> {
        Self::stack_seam_windows(self, col, top_idx)
    }

    fn resize_focused_coupled(&mut self, dx_px: f32, dy_px: f32, input: LayoutInput) -> bool {
        Self::resize_focused_coupled(self, dx_px, dy_px, input)
    }

    fn equalize_splits(&mut self, input: LayoutInput) -> bool {
        Self::equalize_splits(self, input)
    }

    fn split_gutters(&self, input: LayoutInput, view_offset: f32) -> Vec<SplitGutter> {
        Self::split_gutters(self, input, view_offset)
    }

    fn hit_test_split_gutter(
        &self,
        input: LayoutInput,
        view_offset: f32,
        screen_px: Vec2,
    ) -> Option<SplitGutter> {
        Self::hit_test_split_gutter(self, input, view_offset, screen_px)
    }

    fn cycle_width_preset(&mut self, forward: bool, input: LayoutInput) -> bool {
        self.cycle_width(forward, input.working_area.width, input.gap, input.pad)
    }

    fn cycle_height_preset(&mut self, forward: bool, input: LayoutInput) -> bool {
        self.cycle_height(forward, input.working_area.height, input.gap, input.pad)
    }

    fn toggle_full_width(&mut self) -> bool {
        if self.active >= self.columns.len() {
            return false;
        }
        let col = &mut self.columns[self.active];
        col.full_width = !col.full_width;
        if !col.full_width {
            self.reflow_proportions_to_fill();
        }
        true
    }

    fn is_window_full_width(&self, id: WindowId) -> bool {
        self.columns
            .iter()
            .find(|c| c.panes.iter().any(|w| w.contains(id)))
            .is_some_and(|c| c.full_width)
    }

    fn set_window_full_width(&mut self, id: WindowId, full: bool) -> bool {
        let Some(idx) = self
            .columns
            .iter()
            .position(|c| c.panes.iter().any(|w| w.contains(id)))
        else {
            return false;
        };
        if self.columns[idx].full_width == full {
            return false;
        }
        self.columns[idx].full_width = full;
        if !full {
            self.reflow_proportions_to_fill();
        }
        true
    }

    fn toggle_tabbed(&mut self) -> bool {
        let Some(col) = self.columns.get_mut(self.active) else {
            return false;
        };
        col.display = match col.display {
            Display::Normal => Display::Tabbed,
            Display::Tabbed => Display::Normal,
        };
        true
    }

    fn layout(
        &self,
        input: LayoutInput,
        workspace_origin: Vec3,
        depth_of: &dyn Fn(WindowId) -> f32,
    ) -> Vec<PlacedWindow> {
        let win_count: usize = self
            .columns
            .iter()
            .flat_map(|c| c.panes.iter())
            .map(|p| 1 + p.back.len())
            .sum();
        let mut out = Vec::with_capacity(win_count);
        self.layout_into(input, workspace_origin, depth_of, &mut out);
        out
    }

    fn layout_into(
        &self,
        input: LayoutInput,
        workspace_origin: Vec3,
        depth_of: &dyn Fn(WindowId) -> f32,
        out: &mut Vec<PlacedWindow>,
    ) {
        self.place_3d_into(input, workspace_origin, depth_of, out);
    }

    fn view_target(&self, input: LayoutInput, current_offset: f32) -> f32 {
        self.view_x_target(
            input.working_area.width,
            input.gap,
            input.pad,
            input.centering,
            current_offset,
        )
    }

    fn content_width(&self, input: LayoutInput) -> f32 {
        self.strip_width(input.working_area.width, input.gap, input.pad)
    }

    fn drag_hint(&self, local_pt: Vec2, input: LayoutInput) -> Option<LayoutHint> {
        let view = (input.working_area.width, input.working_area.height);
        let (at, local_rect) =
            self.preview_drag_hint_parts(None, local_pt, view, input.gap, input.pad);
        let label = match at {
            InsertPosition::NewColumn(i) => format!("new column {i}"),
            InsertPosition::InColumn { column, pane } => format!("column {column}, pane {pane}"),
        };
        Some(LayoutHint { local_rect, label })
    }

    fn drag_hint_for(
        &self,
        dragged: WindowId,
        local_pt: Vec2,
        input: LayoutInput,
    ) -> Option<LayoutHint> {
        let view = (input.working_area.width, input.working_area.height);
        let (at, local_rect) =
            self.preview_drag_hint_parts(Some(dragged), local_pt, view, input.gap, input.pad);
        let label = match at {
            InsertPosition::NewColumn(i) => format!("new column {i}"),
            InsertPosition::InColumn { column, pane } => format!("column {column}, pane {pane}"),
        };
        Some(LayoutHint { local_rect, label })
    }

    fn drag_hint_rect_for(
        &self,
        dragged: WindowId,
        local_pt: Vec2,
        input: LayoutInput,
    ) -> Option<Rect2D> {
        let view = (input.working_area.width, input.working_area.height);
        Some(
            self.preview_drag_hint_parts(Some(dragged), local_pt, view, input.gap, input.pad)
                .1,
        )
    }

    fn tab_siblings(&self, id: WindowId) -> Vec<WindowId> {
        let Some((c, _)) = self.find(id) else {
            return Vec::new();
        };
        let col = &self.columns[c];
        if col.display == Display::Tabbed && col.panes.len() > 1 {
            col.panes.iter().map(|p| p.id).collect()
        } else {
            Vec::new()
        }
    }

    fn is_inactive_tab(&self, id: WindowId) -> bool {
        let Some((c, p)) = self.find(id) else {
            return false;
        };
        let col = &self.columns[c];
        col.display == Display::Tabbed && col.panes.len() > 1 && col.active != p
    }

    fn z_stack_siblings(&self, id: WindowId) -> Vec<WindowId> {
        Self::z_stack_siblings(self, id)
    }

    fn z_stack_front_of(&self, id: WindowId) -> Option<WindowId> {
        Self::z_stack_front_of(self, id)
    }

    fn insert_z_stack_layer(&mut self, target: WindowId, layer: WindowId, promote: bool) -> bool {
        Self::insert_z_stack_layer(self, target, layer, promote)
    }

    fn cycle_z_stack(&mut self, forward: bool) -> Option<WindowId> {
        Self::cycle_z_stack(self, forward)
    }

    fn promote_z_stack_layer(&mut self, id: WindowId) -> bool {
        Self::promote_z_stack_layer(self, id)
    }

    fn swap_z_stack_layer(&mut self, forward: bool) -> bool {
        Self::swap_z_stack_layer(self, forward)
    }

    fn pop_out_z_stack(&mut self, layer: WindowId, input: LayoutInput, view_offset: f32) -> bool {
        Self::pop_out_z_stack(self, layer, input, view_offset)
    }

    fn attach_to_z_stack(&mut self, target: WindowId, layer: WindowId, promote: bool) -> bool {
        Self::attach_to_z_stack(self, target, layer, promote)
    }

    fn drop_window(&mut self, id: WindowId, local_pt: Vec2, input: LayoutInput) -> bool {
        let carried_backs: Vec<WindowId> = self
            .z_stack_siblings(id)
            .into_iter()
            .filter(|&w| w != id)
            .collect();
        for &b in &carried_backs {
            self.remove(b);
        }
        self.remove(id);
        let view = (input.working_area.width, input.working_area.height);
        let at = self.insert_position(local_pt, view, input.gap, input.pad);
        match at {
            InsertPosition::NewColumn(i) => {
                let anchor = if self.columns.is_empty() {
                    None
                } else {
                    Some(i.min(self.columns.len() - 1))
                };
                let drop_view_offset = anchor
                    .and_then(|c| {
                        self.column_spans(view.0, input.gap, input.pad)
                            .get(c)
                            .copied()
                    })
                    .map_or(0.0, |(x, w)| {
                        if x + w + input.pad <= view.0 + VIEW_FIT_EPS {
                            0.0
                        } else {
                            (x - input.pad).max(0.0)
                        }
                    });
                self.insert_column_into_viewport(
                    id,
                    anchor,
                    Some(i),
                    input,
                    drop_view_offset,
                    true,
                );
            }
            InsertPosition::InColumn { column, pane } => {
                self.add_pane(column, Some(pane), id, true);
                self.reflow_to_fill(input);
            }
        }
        for b in carried_backs {
            let _ = self.insert_z_stack_layer(id, b, false);
        }
        true
    }

    fn windows(&self) -> Vec<WindowId> {
        let win_count: usize = self
            .columns
            .iter()
            .flat_map(|c| c.panes.iter())
            .map(|p| 1 + p.back.len())
            .sum();
        let mut out = Vec::with_capacity(win_count);
        for c in &self.columns {
            for p in &c.panes {
                out.extend(p.iter_layers());
            }
        }
        out
    }

    fn for_each_window(&self, f: &mut dyn FnMut(WindowId)) {
        for c in &self.columns {
            for p in &c.panes {
                for id in p.iter_layers() {
                    f(id);
                }
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    fn save_state(&self) -> Option<serde_json::Value> {
        serde_json::to_value(self).ok()
    }

    fn load_state(&mut self, state: &serde_json::Value) -> bool {
        if !state
            .as_object()
            .and_then(|o| o.get("columns"))
            .is_some_and(serde_json::Value::is_array)
        {
            return false;
        }
        match serde_json::from_value::<Self>(state.clone()) {
            Ok(mut loaded) => {
                sanitize_strip_settings(&mut loaded);
                let mut seen = BTreeSet::new();
                for col in &mut loaded.columns {
                    let mut new_panes = Vec::with_capacity(col.panes.len());
                    let mut new_active: Option<usize> = None;
                    for (orig_p, mut pane) in std::mem::take(&mut col.panes).into_iter().enumerate()
                    {
                        let mut layers = Vec::with_capacity(1 + pane.back.len());
                        for wid in std::iter::once(pane.id).chain(pane.back) {
                            if seen.insert(wid) {
                                layers.push(wid);
                            }
                        }
                        if layers.is_empty() {
                            continue;
                        }
                        if orig_p >= col.active && new_active.is_none() {
                            new_active = Some(new_panes.len());
                        }
                        pane.id = layers.remove(0);
                        pane.back = layers;
                        pane.height =
                            sanitize_pane_height(pane.height, loaded.height_presets.len());
                        new_panes.push(pane);
                    }
                    if !new_panes.is_empty() {
                        col.active = new_active.unwrap_or_else(|| new_panes.len() - 1);
                    }
                    col.panes = new_panes;
                    col.preset = col.preset.filter(|&p| p < loaded.width_presets.len());
                    col.width = sanitize_column_width(col.width);
                    col.split_group = col
                        .split_group
                        .map(|g| sanitize_split_group(g, loaded.width_presets.len()));
                }
                loaded.columns.retain(|c| !c.panes.is_empty());
                if loaded.active >= loaded.columns.len() {
                    loaded.active = loaded.columns.len().saturating_sub(1);
                }
                loaded.prev_on_removal =
                    loaded.prev_on_removal.filter(|&p| p < loaded.columns.len());
                loaded.came_from = loaded.came_from.filter(|&p| p < loaded.columns.len());
                let max_gid = loaded
                    .columns
                    .iter()
                    .filter_map(|c| c.split_group.map(|g| g.group_id))
                    .max()
                    .unwrap_or(0);
                loaded.next_split_group_id = loaded
                    .next_split_group_id
                    .max(max_gid.saturating_add(1))
                    .max(1);
                *self = loaded;
                true
            }
            Err(_) => false,
        }
    }

    fn load_state_remapped(
        &mut self,
        state: &serde_json::Value,
        remap: &BTreeMap<WindowId, WindowId>,
        claimed: &mut BTreeSet<WindowId>,
    ) -> bool {
        if !state
            .as_object()
            .and_then(|o| o.get("columns"))
            .is_some_and(serde_json::Value::is_array)
        {
            return false;
        }
        let Ok(mut loaded) = serde_json::from_value::<Self>(state.clone()) else {
            return false;
        };
        sanitize_strip_settings(&mut loaded);
        let orig_cols = std::mem::take(&mut loaded.columns);
        let orig_active = loaded.active;
        let orig_prev = loaded.prev_on_removal;
        let orig_came_from = loaded.came_from;

        let mut kept_cols = Vec::with_capacity(orig_cols.len());
        let mut orig_to_new: Vec<Option<usize>> = vec![None; orig_cols.len()];
        for (orig_c, mut col) in orig_cols.into_iter().enumerate() {
            let mut new_panes = Vec::with_capacity(col.panes.len());
            let mut new_active: Option<usize> = None;
            for (orig_p, mut pane) in col.panes.into_iter().enumerate() {
                let mut live_layers = Vec::with_capacity(1 + pane.back.len());
                for saved_id in std::iter::once(pane.id).chain(pane.back) {
                    if let Some(&live_id) = remap.get(&saved_id) {
                        if claimed.insert(live_id) {
                            live_layers.push(live_id);
                        }
                    }
                }
                if live_layers.is_empty() {
                    continue;
                }
                if orig_p >= col.active && new_active.is_none() {
                    new_active = Some(new_panes.len());
                }
                pane.id = live_layers.remove(0);
                pane.back = live_layers;
                pane.height = sanitize_pane_height(pane.height, loaded.height_presets.len());
                new_panes.push(pane);
            }
            if !new_panes.is_empty() {
                col.active = new_active.unwrap_or_else(|| new_panes.len() - 1);
                col.panes = new_panes;
                col.preset = col.preset.filter(|&p| p < loaded.width_presets.len());
                col.width = sanitize_column_width(col.width);
                col.split_group = col
                    .split_group
                    .map(|g| sanitize_split_group(g, loaded.width_presets.len()));
                orig_to_new[orig_c] = Some(kept_cols.len());
                kept_cols.push(col);
            }
        }

        loaded.columns = kept_cols;
        let max_gid = loaded
            .columns
            .iter()
            .filter_map(|c| c.split_group.map(|g| g.group_id))
            .max()
            .unwrap_or(0);
        loaded.next_split_group_id = loaded
            .next_split_group_id
            .max(max_gid.saturating_add(1))
            .max(1);
        loaded.active = if loaded.columns.is_empty() {
            0
        } else if let Some(Some(mapped)) = orig_to_new.get(orig_active) {
            *mapped
        } else {
            orig_to_new
                .iter()
                .skip(orig_active)
                .flatten()
                .copied()
                .next()
                .or_else(|| {
                    orig_to_new
                        .iter()
                        .take(orig_active)
                        .rev()
                        .flatten()
                        .copied()
                        .next()
                })
                .unwrap_or(0)
        };
        loaded.prev_on_removal = orig_prev.and_then(|c| orig_to_new.get(c).copied().flatten());
        loaded.came_from = orig_came_from.and_then(|c| orig_to_new.get(c).copied().flatten());
        *self = loaded;
        true
    }
}

fn sanitize_strip_settings(strip: &mut StripLayout) {
    strip.width_presets.retain(|p| p.is_finite() && *p > 0.0);
    for p in &mut strip.width_presets {
        *p = p.clamp(0.05, 2.0);
    }
    if strip.width_presets.is_empty() {
        strip.width_presets = default_presets();
    }
    strip.height_presets.retain(|p| p.is_finite() && *p > 0.0);
    for p in &mut strip.height_presets {
        *p = p.clamp(0.05, 2.0);
    }
    if strip.height_presets.is_empty() {
        strip.height_presets = default_presets();
    }
    strip.default_width = sanitize_column_width(strip.default_width);
}

fn sanitize_column_width(w: ColumnWidth) -> ColumnWidth {
    match w {
        ColumnWidth::Proportion(p) if p.is_finite() && p > 0.0 => {
            ColumnWidth::Proportion(p.clamp(0.05, 2.0))
        }
        ColumnWidth::Fixed(px) if px.is_finite() && px > 0.0 => {
            ColumnWidth::Fixed(px.clamp(1.0, 16_384.0))
        }
        _ => DEFAULT_WIDTH,
    }
}

fn sanitize_pane_height(h: PaneHeight, preset_count: usize) -> PaneHeight {
    match h {
        PaneHeight::Auto(w) if w.is_finite() && w > 0.0 => PaneHeight::Auto(w.clamp(0.01, 1000.0)),
        PaneHeight::Fixed(px) if px.is_finite() && px > 0.0 => {
            PaneHeight::Fixed(px.clamp(1.0, 16_384.0))
        }
        PaneHeight::Preset(k) if k < preset_count => PaneHeight::Preset(k),
        _ => PaneHeight::Auto(1.0),
    }
}

fn sanitize_saved_width(saved: SavedColumnWidth, preset_count: usize) -> SavedColumnWidth {
    SavedColumnWidth {
        width: sanitize_column_width(saved.width),
        preset: saved.preset.filter(|&p| p < preset_count),
        full_width: saved.full_width,
    }
}

fn sanitize_split_group(group: ColumnSplitGroup, preset_count: usize) -> ColumnSplitGroup {
    ColumnSplitGroup {
        group_id: group.group_id.max(1),
        split_born: group.split_born,
        pre_split: group
            .pre_split
            .map(|s| sanitize_saved_width(s, preset_count)),
        fallback_single: group
            .fallback_single
            .map(|s| sanitize_saved_width(s, preset_count)),
    }
}
