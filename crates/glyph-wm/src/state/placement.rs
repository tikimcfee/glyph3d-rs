//! Layout passes, view-offset easing, world placement, and 3D/screen spatial picking for
//! [`WmState`].

use std::slice;

use super::*;

/// Per-workspace context shared across windows during [`WmState::place_workspace`].
#[derive(Clone, Copy)]
struct PlacePassContext {
    ws_id: WorkspaceId,
    presented: Option<WindowId>,
    out_size: (f32, f32),
    focus: Option<WindowId>,
    titlebar_height: f32,
    configure: bool,
}

/// Which pass of [`WmState::hit_test_ray`] a window belongs to: floating first, then a
/// presented fullscreen window, then the tiled strip.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HitTier {
    Floating,
    Fullscreen,
    Tiled,
}

impl WmState {
    // --- layout passes & view easing ---

    /// After a change to `ws`: refit its view (`follow_view`), keep its output's workspaces
    /// dynamic, and relayout.
    pub(super) fn after_change(&mut self, ws: WorkspaceId, follow_view: bool) {
        if follow_view {
            self.update_view_target(ws);
        }
        if let Some(output) = self.output_of(ws) {
            self.normalize_workspaces(output);
        }
        self.relayout_all();
    }

    /// Point `ws`'s target view offset at its active column by the centering rule, immediately
    /// zeroing offsets on empty workspaces and clamping stale overhanging `view_offset` values
    /// when a strip shrinks or `working_area` widens.
    pub(super) fn update_view_target(&mut self, ws_id: WorkspaceId) {
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            if ws.layout.is_empty() {
                ws.target_view_offset = 0.0;
                ws.view_offset = 0.0;
                return;
            }
            ws.target_view_offset = ws.layout.view_target(input, ws.target_view_offset);
            if self.centering != Centering::Always {
                let max_offset = ws.layout.max_view_offset(input);
                ws.view_offset = ws.view_offset.clamp(0.0, max_offset);
            }
        }
    }

    /// Snap every workspace's `view_offset` straight to its `target_view_offset` (no easing),
    /// re-placing any workspace that moved. Returns `true` if any workspace snapped.
    pub fn snap_views(&mut self) -> bool {
        let mut moved = Vec::new();
        for ws in self.workspaces.values_mut() {
            if ws.view_offset != ws.target_view_offset {
                ws.view_offset = ws.target_view_offset;
                moved.push((ws.id, ws.output));
            }
        }
        let any = !moved.is_empty();
        for (ws, output) in moved {
            self.place_again(ws, output, false);
        }
        any
    }

    /// Snap the `view_offset` of every workspace belonging to `output` straight to its
    /// `target_view_offset` (no easing), re-placing any workspace that moved while leaving
    /// workspaces on other outputs untouched. Returns `true` if any workspace snapped.
    pub fn snap_views_for_output(&mut self, output: OutputId) -> bool {
        let mut moved = Vec::new();
        for ws in self.workspaces.values_mut() {
            if ws.output == output && ws.view_offset != ws.target_view_offset {
                ws.view_offset = ws.target_view_offset;
                moved.push(ws.id);
            }
        }
        let any = !moved.is_empty();
        for ws in moved {
            self.place_again(ws, output, false);
        }
        any
    }

    /// Ease every workspace's view offset toward its target by `dt_secs`, re-placing the windows
    /// that scrolled (no configures: sizes are unchanged). Whether any view is still moving.
    pub fn tick(&mut self, dt_secs: f32) -> bool {
        self.tick_workspaces(None, dt_secs)
    }

    /// Ease only `output`'s workspaces' view offsets toward their targets by `dt_secs`, re-placing
    /// scrolled windows on `output` alone so mixed-rate multi-output hosts never wake or double-step
    /// sibling outputs. Returns whether any workspace on `output` is still moving.
    pub fn tick_output(&mut self, output: OutputId, dt_secs: f32) -> bool {
        self.tick_workspaces(Some(output), dt_secs)
    }

    /// Whether any workspace owned by `output` currently has an unsettled `view_offset` animation.
    #[must_use]
    pub fn has_pending_view_animation(&self, output: OutputId) -> bool {
        self.workspaces
            .values()
            .any(|ws| ws.output == output && (ws.target_view_offset - ws.view_offset) != 0.0)
    }

    fn tick_workspaces(&mut self, filter_output: Option<OutputId>, dt_secs: f32) -> bool {
        let ease = if self.view_ease_rate.is_finite() && self.view_ease_rate > 0.0 {
            self.view_ease_rate
        } else {
            VIEW_EASE_RATE
        };
        let snap = if self.view_snap.is_finite() && self.view_snap > 0.0 {
            self.view_snap
        } else {
            VIEW_SNAP
        };
        let k = 1.0 - (-ease * dt_secs.max(0.0)).exp();
        const STACK_MOVED: usize = 8;
        let mut moved_stack = [(WorkspaceId(0), OutputId(0)); STACK_MOVED];
        let mut moved_len = 0usize;
        let mut moved_overflow = Vec::new();
        let mut animating = false;
        for ws in self.workspaces.values_mut() {
            if filter_output.is_some_and(|out| ws.output != out) {
                continue;
            }
            let diff = ws.target_view_offset - ws.view_offset;
            if diff == 0.0 {
                continue;
            }
            if diff.abs() <= snap {
                ws.view_offset = ws.target_view_offset;
            } else {
                let prev = ws.view_offset;
                let next = prev + diff * k;
                if (dt_secs > 0.0 && next == prev) || (ws.target_view_offset - next).abs() <= snap {
                    ws.view_offset = ws.target_view_offset;
                } else {
                    ws.view_offset = next;
                    animating = true;
                }
            }
            if moved_len < STACK_MOVED {
                moved_stack[moved_len] = (ws.id, ws.output);
                moved_len += 1;
            } else {
                moved_overflow.push((ws.id, ws.output));
            }
        }
        for &(ws, output) in &moved_stack[..moved_len] {
            self.place_again(ws, output, false);
        }
        for (ws, output) in moved_overflow {
            self.place_again(ws, output, false);
        }
        animating
    }

    /// Compute cumulative world-X offsets (`col_x[grid_col]`) for `out`'s 2D growing grid into
    /// caller-provided `offsets` slice so common grids avoid heap allocation.
    fn fill_grid_column_offsets(&self, out: &Output, input: LayoutInput, offsets: &mut [f32]) {
        let max_cols = offsets.len();
        if max_cols == 0 {
            return;
        }
        let wa = input.working_area;
        let base_cell_w = out.logical_size.0.max(wa.x + wa.width).max(1.0);
        let spacing = self.workspace_x_spacing.max(0.0);

        const STACK_COLS: usize = 16;
        let mut compute = |col_right: &mut [f32], col_left_overhang: &mut [f32]| {
            for row in &out.workspace_grid {
                for (c, &ws_id) in row.iter().enumerate() {
                    let Some(ws) = self.workspaces.get(&ws_id) else {
                        continue;
                    };
                    let strip_w = ws.layout.content_width(input).max(0.0);
                    let active_scroll = ws.view_offset.max(ws.target_view_offset).max(0.0);
                    match self.navigation_mode {
                        NavigationMode::CameraPan => {
                            let right = (wa.x + strip_w).max(base_cell_w + active_scroll);
                            col_right[c] = col_right[c].max(right);
                        }
                        NavigationMode::RowSlide => {
                            let right = (wa.x + strip_w).max(base_cell_w);
                            col_right[c] = col_right[c].max(right);
                            if c > 0 {
                                let overhang = (active_scroll - wa.x).max(0.0);
                                col_left_overhang[c] = col_left_overhang[c].max(overhang);
                            }
                        }
                    }
                }
            }
            let mut x = 0.0f32;
            for c in 0..max_cols {
                if c > 0 {
                    x += col_right[c - 1] + spacing + col_left_overhang[c];
                }
                offsets[c] = x;
            }
        };

        if max_cols <= STACK_COLS {
            let mut col_right = [base_cell_w; STACK_COLS];
            let mut col_left_overhang = [0.0f32; STACK_COLS];
            compute(
                &mut col_right[..max_cols],
                &mut col_left_overhang[..max_cols],
            );
        } else {
            let mut col_right = vec![base_cell_w; max_cols];
            let mut col_left_overhang = vec![0.0f32; max_cols];
            compute(&mut col_right, &mut col_left_overhang);
        }
    }

    /// Recompute layout poses, clip boxes, and `Configure` effects (for windows whose size or
    /// state changed) for all workspaces, announcing changed live working areas.
    pub fn relayout_all(&mut self) {
        const STACK_OUTS: usize = 4;
        if self.outputs.len() <= STACK_OUTS {
            let mut out_buf = [OutputId(0); STACK_OUTS];
            let mut n = 0usize;
            for &id in self.outputs.keys() {
                out_buf[n] = id;
                n += 1;
            }
            for &out_id in &out_buf[..n] {
                self.relayout_output(out_id);
            }
        } else {
            let out_ids: Vec<OutputId> = self.outputs.keys().copied().collect();
            for out_id in out_ids {
                self.relayout_output(out_id);
            }
        }
    }

    fn relayout_output(&mut self, out_id: OutputId) {
        // Refresh cached layer geometry first so direct `wm.layers` edits followed by
        // `relayout_all()` always observe up-to-date `working_area` and `placed` rects.
        self.rebuild_layer_cache_for(out_id);
        let live_working_area = self.working_area(out_id);
        if let Some(fx) = self
            .layer_cache
            .record_announced_working_area(out_id, live_working_area)
        {
            self.effects.push(fx);
        }
        let input = self.layout_input(out_id);
        let layout_area = input.working_area;
        let Some(out) = self.outputs.get(&out_id) else {
            return;
        };
        let (ox, oy) = out.position;
        let max_cols = out.workspace_grid.iter().map(Vec::len).max().unwrap_or(0);
        let row_stride = out.logical_size.1.max(layout_area.y + layout_area.height)
            + self.workspace_y_spacing.max(0.0);
        let fallback_stride = out.logical_size.0.max(layout_area.x + layout_area.width)
            + self.workspace_x_spacing.max(0.0);

        const STACK_COLS: usize = 16;
        let mut stack_offsets = [0.0f32; STACK_COLS];
        let mut heap_offsets = Vec::new();
        let col_offsets: &[f32] = if max_cols <= STACK_COLS {
            self.fill_grid_column_offsets(out, input, &mut stack_offsets[..max_cols]);
            &stack_offsets[..max_cols]
        } else {
            heap_offsets.resize(max_cols, 0.0);
            self.fill_grid_column_offsets(out, input, &mut heap_offsets);
            &heap_offsets
        };

        const STACK_WS: usize = 16;
        let mut ws_stack = [WorkspaceId(0); STACK_WS];
        let ws_heap: Vec<WorkspaceId>;
        let ws_len = out.workspaces.len();
        let ws_ids: &[WorkspaceId] = if ws_len <= STACK_WS {
            ws_stack[..ws_len].copy_from_slice(&out.workspaces);
            &ws_stack[..ws_len]
        } else {
            ws_heap = out.workspaces.clone();
            &ws_heap
        };

        for &ws_id in ws_ids {
            if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                let col_x = col_offsets
                    .get(ws.grid_col)
                    .copied()
                    .unwrap_or((ws.grid_col as f32) * fallback_stride);
                let row_y = -(ws.grid_row as f32) * row_stride;
                let row_z = -(ws.grid_row as f32) * self.workspace_z_spacing;
                ws.world_origin = Vec3::new(
                    ox + layout_area.x + col_x,
                    -oy - layout_area.y + row_y,
                    row_z,
                );
            }
            self.place_workspace(ws_id, input, true);
        }
        self.effects.push(WmEffect::Damage { output: out_id });
    }

    /// Place `ws`'s windows again after a scroll or a floating change, and have `output` redrawn.
    pub(super) fn place_again(&mut self, ws: WorkspaceId, output: OutputId, configure: bool) {
        let input = self.layout_input(output);
        self.place_workspace(ws, input, configure);
        self.effects.push(WmEffect::Damage { output });
    }

    /// Where `ws`'s output's top-left sits in world space on `ws`'s row.
    pub(super) fn output_anchor(&self, ws: &Workspace, input: LayoutInput) -> Vec3 {
        ws.world_origin + Vec3::new(-input.working_area.x, input.working_area.y, 0.0)
    }

    /// Populate `placed` with `ws_id`'s strip, presented fullscreen override, and floating windows.
    fn collect_workspace_placements(
        &self,
        ws_id: WorkspaceId,
        input: LayoutInput,
        placed: &mut Vec<PlacedWindow>,
    ) -> Option<(Option<WindowId>, usize, (f32, f32))> {
        let ws = self.workspaces.get(&ws_id)?;
        let out_size = self.outputs.get(&ws.output).map(|o| o.logical_size)?;
        let windows = &self.windows;
        let depth_of = |id: WindowId| windows.get(&id).map_or(0.0, |w| w.bounds.depth);
        let (scrolled, viewport_x_offset) = match self.navigation_mode {
            NavigationMode::CameraPan => (ws.world_origin, ws.view_offset),
            NavigationMode::RowSlide => {
                (ws.world_origin - Vec3::new(ws.view_offset, 0.0, 0.0), 0.0)
            }
        };
        ws.layout.layout_into(input, scrolled, &depth_of, placed);
        let tiled_count = placed.len();
        let anchor = self.output_anchor(ws, input);
        let presented = ws.presented();
        if let Some(fs) = presented {
            if let Some(p) = placed.iter_mut().find(|p| p.id == fs) {
                let local_rect = Rect2D::new(0.0, 0.0, out_size.0, out_size.1);
                p.local_rect = local_rect;
                p.pose = Transform3D::from_translation(
                    anchor + Vec3::new(viewport_x_offset, 0.0, self.fullscreen_z_lift),
                );
                p.bounds = Bounds3D::volume(out_size.0, out_size.1, depth_of(fs));
                p.clip = ClipBox::from_slab(p.pose, p.bounds);
                p.shown = true;
                p.z_stack_depth = 0;
            }
        }
        for (i, &id) in ws.floating.iter().enumerate() {
            let Some(rect) = windows.get(&id).and_then(|w| w.floating_rect) else {
                continue;
            };
            let pose = Transform3D::from_translation(
                anchor
                    + Vec3::new(
                        rect.x + viewport_x_offset,
                        -rect.y,
                        self.floating_z_lift + i as f32 * self.floating_z_step,
                    ),
            );
            let bounds = Bounds3D::volume(rect.width, rect.height, depth_of(id));
            placed.push(PlacedWindow {
                id,
                local_rect: rect,
                pose,
                bounds,
                clip: ClipBox::from_slab(pose, bounds),
                shown: true,
                tab_info: None,
                z_stack_depth: 0,
            });
        }
        Some((presented, tiled_count, out_size))
    }

    /// Place `ws_id`'s windows: the strip scrolled by its view offset, its floating layer, and a
    /// presented fullscreen window; send configures for changed sizes or states when `configure`.
    fn place_workspace(&mut self, ws_id: WorkspaceId, input: LayoutInput, configure: bool) {
        let mut placed = std::mem::take(&mut self.place_scratch);
        placed.clear();

        let Some((presented, tiled_count, out_size)) =
            self.collect_workspace_placements(ws_id, input, &mut placed)
        else {
            self.place_scratch = placed;
            return;
        };

        let ctx = PlacePassContext {
            ws_id,
            presented,
            out_size,
            focus: self.seat.keyboard_focus,
            titlebar_height: self.titlebar_height,
            configure,
        };
        for (idx, p) in placed.iter().copied().enumerate() {
            self.apply_placed_window(ctx, p, idx >= tiled_count);
        }
        self.place_scratch = placed;
    }

    fn apply_placed_window(
        &mut self,
        ctx: PlacePassContext,
        p: PlacedWindow,
        from_floating_tail: bool,
    ) {
        let PlacePassContext {
            ws_id,
            presented,
            out_size,
            focus,
            titlebar_height,
            configure,
        } = ctx;
        let is_floating = from_floating_tail
            || self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.floating.contains(&p.id));
        let is_fullscreen = presented == Some(p.id);
        let is_maximized = !is_fullscreen
            && !is_floating
            && self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.layout.is_window_full_width(p.id));
        let serial_needed = {
            let Some(win) = self.windows.get_mut(&p.id) else {
                return;
            };
            // Floating windows always clamp & snap to their `SizeConstraints` (accounting for
            // `titlebar_height` so `step_y` snaps content height rather than outer height).
            // Tiled and fullscreen windows with discrete cell-step constraints (e.g. terminals)
            // keep their allocated slot bounds fixed so live font-size zoom reflows `cols × rows`
            // inside a steady tiled frame and never clips rightmost columns in narrow splits.
            let discrete_stepped =
                win.constraints.step_x.is_some() || win.constraints.step_y.is_some();
            let (cw, ch) = if is_floating {
                Self::fit_floating_size(
                    win.constraints,
                    p.bounds.width,
                    p.bounds.height,
                    out_size,
                    titlebar_height,
                )
            } else if is_fullscreen || discrete_stepped {
                let mut w = p.bounds.width.max(1.0);
                let mut h = p.bounds.height.max(1.0);
                if !is_fullscreen {
                    if let Some(mw) = win.constraints.max_width {
                        w = w.min(mw.max(win.constraints.min_width));
                    }
                    if let Some(mh) = win.constraints.max_height {
                        h = h.min(mh.max(win.constraints.min_height));
                    }
                }
                (w, h)
            } else {
                win.constraints.clamp_size(p.bounds.width, p.bounds.height)
            };
            win.pose = p.pose;
            win.bounds = Bounds3D::volume(cw, ch, p.bounds.depth);
            if is_floating {
                let rect = Rect2D::new(p.local_rect.x, p.local_rect.y, cw, ch);
                win.floating_rect = Some(rect);
                win.local_rect = rect;
                win.clip = Some(if cw == p.bounds.width && ch == p.bounds.height {
                    p.clip
                } else {
                    ClipBox::from_slab(win.pose, win.bounds)
                });
            } else {
                // Clip to the layout slot so oversized min-width constraints never bleed over neighbors.
                let clip_bounds = Bounds3D::volume(
                    p.bounds.width.min(cw),
                    p.bounds.height.min(ch),
                    p.bounds.depth,
                );
                win.clip = Some(if clip_bounds == p.bounds {
                    p.clip
                } else {
                    ClipBox::from_slab(win.pose, clip_bounds)
                });
                win.local_rect = p.local_rect;
            }
            win.visible = p.shown;
            win.z_stack_depth = if is_floating || is_fullscreen {
                0
            } else {
                p.z_stack_depth
            };
            win.flags.focused = focus == Some(p.id);
            win.flags.fullscreen = is_fullscreen;
            win.flags.maximized = is_maximized;
            win.flags.resizing = self.resize_drag.contains(p.id);
            configure
                && win.configured.is_none_or(|c| {
                    c.width != cw
                        || c.height != ch
                        || c.depth != p.bounds.depth
                        || c.flags != win.flags
                })
        };
        if !serial_needed {
            return;
        }
        let serial = self.alloc_serial();
        if let Some(win) = self.windows.get_mut(&p.id) {
            let cfg = WindowConfigure {
                serial,
                width: win.bounds.width,
                height: win.bounds.height,
                depth: win.bounds.depth,
                flags: win.flags,
            };
            win.pending_configure = Some(cfg);
            win.configured = Some(cfg);
            self.effects.push(WmEffect::ConfigureWindow {
                window: p.id,
                surface: win.surface,
                configure: cfg,
            });
        }
    }

    // --- spatial queries & hit testing ---

    /// Deterministic output-local hit/hover rectangles for every draggable split divider on
    /// `output`'s active viewport (empty while in overview, fullscreen, or on an empty viewport).
    #[must_use]
    pub fn split_gutters(&self, output: OutputId) -> Vec<SplitGutter> {
        let Some(out) = self.outputs.get(&output) else {
            return Vec::new();
        };
        if out.overview {
            return Vec::new();
        }
        let Some(ws) = self.workspaces.get(&out.active_workspace) else {
            return Vec::new();
        };
        if ws.is_empty() || ws.presented().is_some() {
            return Vec::new();
        }
        let input = self.layout_input(output);
        ws.layout.split_gutters(input, ws.view_offset)
    }

    /// Hit-test `screen_px` (output-local logical pixels) against `output`'s visible split
    /// gutters. Returns `None` if a floating window covers `screen_px` or no gutter matches.
    #[must_use]
    pub fn hit_test_split_gutter(&self, output: OutputId, screen_px: Vec2) -> Option<SplitGutter> {
        let out = self.outputs.get(&output)?;
        if out.overview {
            return None;
        }
        let ws = self.workspaces.get(&out.active_workspace)?;
        if ws.is_empty() || ws.presented().is_some() {
            return None;
        }
        for &fid in &ws.floating {
            if self
                .windows
                .get(&fid)
                .and_then(|w| w.floating_rect)
                .is_some_and(|r| r.contains(screen_px))
            {
                return None;
            }
        }
        let input = self.layout_input(output);
        ws.layout
            .hit_test_split_gutter(input, ws.view_offset, screen_px)
    }

    /// Compute the world-Y-down drag drop target rectangle for dragging `window` to strip
    /// coordinate `strip_pt` on `workspace`.
    ///
    /// Coordinates match `glyph-compose`'s `ComposeFrame::drag_hint` convention
    /// (`model = scale(1, -1, 1)`): `(x, y)` maps directly to world `(x, -y)`.
    #[must_use]
    pub fn drag_hint_world(
        &self,
        window: WindowId,
        workspace: WorkspaceId,
        strip_pt: Vec2,
    ) -> Option<Rect2D> {
        let ws = self.workspaces.get(&workspace)?;
        let input = self.layout_input(ws.output);
        let local_rect = ws.layout.drag_hint_rect_for(window, strip_pt, input)?;
        let scroll_x = match self.navigation_mode {
            NavigationMode::CameraPan => 0.0,
            NavigationMode::RowSlide => ws.view_offset,
        };
        Some(Rect2D::new(
            ws.world_origin.x - scroll_x + local_rect.x,
            -ws.world_origin.y + local_rect.y,
            local_rect.width,
            local_rect.height,
        ))
    }

    /// Strip coordinates under screen pixel `screen_px` of `output`'s active workspace (the
    /// space `DropWindow` and `drag_hint` take), assuming the ortho camera frames the output.
    #[must_use]
    pub fn screen_to_strip(
        &self,
        output: OutputId,
        screen_px: Vec2,
    ) -> Option<(WorkspaceId, Vec2)> {
        let out = self.outputs.get(&output)?;
        let ws = self.workspaces.get(&out.active_workspace)?;
        let la = self.layout_area(output);
        Some((
            ws.id,
            Vec2::new(screen_px.x - la.x + ws.view_offset, screen_px.y - la.y),
        ))
    }

    /// The workspaces a pointer can reach on `out`: all of them in overview or perspective, else
    /// the active one (zero allocations).
    pub(super) fn reachable_workspaces<'a>(&self, out: &'a Output) -> &'a [WorkspaceId] {
        if out.overview || self.projection == CameraProjection::Perspective {
            &out.workspaces
        } else {
            slice::from_ref(&out.active_workspace)
        }
    }

    /// Ray-hit test against the visible windows on `output`'s reachable workspaces: floating
    /// windows first, then a presented fullscreen window, then the tiled strip; the nearest hit
    /// of the first pass that hits wins.
    #[must_use]
    pub fn hit_test_ray(&self, output: OutputId, ray: Ray3D) -> PointerHit {
        let Some(out) = self.outputs.get(&output) else {
            return PointerHit::empty();
        };
        let mut tiers: [Option<PointerHit>; 3] = [None, None, None];
        let windows = &self.windows;
        let mut test_window = |id: WindowId, tier: HitTier| {
            let Some(win) = windows.get(&id).filter(|w| w.visible) else {
                return;
            };
            // Intersect against the slot-clipped extents so hit-testing agrees with `win.clip`.
            let hit_bounds = if win.local_rect.width > 0.0 && win.local_rect.height > 0.0 {
                Bounds3D::volume(
                    win.bounds.width.min(win.local_rect.width),
                    win.bounds.height.min(win.local_rect.height),
                    win.bounds.depth,
                )
            } else {
                win.bounds
            };
            let Some((distance, local_pos)) = ray.intersect_slab_front(win.pose, hit_bounds) else {
                return;
            };
            let slot = &mut tiers[tier as usize];
            if slot.is_none_or(|b| distance < b.distance) {
                *slot = Some(PointerHit {
                    target: HitTarget::Window(id),
                    local_pos,
                    distance,
                });
            }
        };
        for &ws_id in self.reachable_workspaces(out) {
            let Some(ws) = self.workspaces.get(&ws_id) else {
                continue;
            };
            let presented = ws.presented();
            for &id in &ws.floating {
                test_window(id, HitTier::Floating);
            }
            ws.layout.for_each_window(&mut |id| {
                let tier = if presented == Some(id) {
                    HitTier::Fullscreen
                } else {
                    HitTier::Tiled
                };
                test_window(id, tier);
            });
        }
        tiers
            .into_iter()
            .flatten()
            .next()
            .unwrap_or_else(PointerHit::empty)
    }

    /// Full pointer pick for `output`: visible `Overlay` and `Top` layer surfaces under
    /// `screen_px` (front-most first), then windows along `ray` ([`Self::hit_test_ray`]), then
    /// `Bottom` and `Background` layer surfaces.
    #[cfg(test)]
    pub(crate) fn hit_test_screen(
        &self,
        output: OutputId,
        screen_px: Vec2,
        ray: Ray3D,
    ) -> PointerHit {
        let (_, placed) = self.layers_for_output(output);
        let layer_hit = |zs: &[LayerZ]| {
            zs.iter().find_map(|z| {
                placed
                    .iter()
                    .rev()
                    .filter(|p| p.layer == *z)
                    .find(|p| p.rect.contains(screen_px))
                    .map(|p| PointerHit {
                        target: HitTarget::Layer(p.id),
                        local_pos: screen_px - Vec2::new(p.rect.x, p.rect.y),
                        distance: 0.0,
                    })
            })
        };
        if let Some(hit) = layer_hit(&[LayerZ::Overlay, LayerZ::Top]) {
            return hit;
        }
        let hit = self.hit_test_ray(output, ray);
        if hit.target != HitTarget::Empty {
            return hit;
        }
        layer_hit(&[LayerZ::Bottom, LayerZ::Background]).unwrap_or(hit)
    }
}
