//! Bringing a saved [`WmSnapshot`] back onto the live state, in three steps: **validate** what
//! is saved against what is live, **rebuild** every workspace from it, and **normalise** the
//! result (focus, dynamic workspaces, views) so it is a state the manager could have reached on
//! its own. Every live window ends up on exactly one workspace, whatever the snapshot says.

use super::*;

type GridRowBuckets = BTreeMap<(usize, usize), Vec<(usize, usize, WorkspaceId)>>;

/// One restore under way: the snapshot, how its ids map to live ones, and what is done so far.
pub(super) struct Restore<'a> {
    wm: &'a mut WmState,
    snap: &'a WmSnapshot,
    /// Saved window to the live window standing in for it.
    windows: BTreeMap<WindowId, WindowId>,
    /// Saved output to the live output its workspaces go to.
    outputs: BTreeMap<OutputId, OutputId>,
    /// The saved output each live output takes its active workspace and overview from.
    shown: BTreeMap<OutputId, &'a OutputSnapshot>,
    /// The live output that takes whatever has no output of its own.
    primary: OutputId,
    /// Saved workspace to the one rebuilt from it.
    rebuilt: BTreeMap<WorkspaceId, WorkspaceId>,
    /// Live windows that already have their place.
    claimed: BTreeSet<WindowId>,
    /// Per-live-output 2D grid buckets keyed by `(saved_output_rank, row_key)` holding
    /// `(col_key, seq, live_workspace_id)` entries.
    grid_buckets: BTreeMap<OutputId, GridRowBuckets>,
    /// Per-`(live_output, saved_output_rank)` counter for legacy snapshots lacking `grid_row`.
    next_legacy_row: BTreeMap<(OutputId, usize), usize>,
    /// Monotonic sequence counter for deterministic tie-breaking on duplicate `(grid_row, grid_col)`.
    seq: usize,
    /// The projection and outputs before the restore, to announce what it changed.
    before: (CameraProjection, BTreeMap<OutputId, Output>),
}

impl<'a> Restore<'a> {
    // --- validate ---

    /// Match `snap` to the live outputs and windows, changing nothing. `None` when the snapshot
    /// is of another version or there is no output to restore onto.
    pub(super) fn validate(
        wm: &'a mut WmState,
        snap: &'a WmSnapshot,
        window_remap: &BTreeMap<WindowId, WindowId>,
    ) -> Option<Self> {
        if snap.version != STORE_VERSION {
            return None;
        }
        let primary = wm
            .seat
            .active_output
            .filter(|o| wm.outputs.contains_key(o))
            .or_else(|| wm.outputs.keys().next().copied())?;
        let windows = window_remap
            .iter()
            .filter(|(_, live)| wm.windows.contains_key(live))
            .map(|(&saved, &live)| (saved, live))
            .collect();

        // An output is the same one when it has the same name; the rest share the primary.
        let mut outputs = BTreeMap::new();
        let mut shown = BTreeMap::new();
        for saved in &snap.outputs {
            let same = |o: &&Output| o.name == saved.name && !shown.contains_key(&o.id);
            if let Some(live) = wm.outputs.values().find(same).map(|o| o.id) {
                outputs.insert(saved.id, live);
                shown.insert(live, saved);
            }
        }
        for saved in &snap.outputs {
            let live = *outputs.entry(saved.id).or_insert(primary);
            shown.entry(live).or_insert(saved);
        }
        Some(Self {
            before: (wm.projection, wm.outputs.clone()),
            wm,
            snap,
            windows,
            outputs,
            shown,
            primary,
            rebuilt: BTreeMap::new(),
            claimed: BTreeSet::new(),
            grid_buckets: BTreeMap::new(),
            next_legacy_row: BTreeMap::new(),
            seq: 0,
        })
    }

    /// The saved workspaces, in the order their outputs list them, then any no output lists.
    fn saved_workspaces(&self) -> Vec<&'a WorkspaceSnapshot> {
        let outputs = self.snap.outputs.iter();
        let listed: Vec<WorkspaceId> = outputs.flat_map(|o| &o.workspaces).copied().collect();
        let mut all: Vec<&WorkspaceSnapshot> = self.snap.workspaces.iter().collect();
        all.sort_by_key(|ws| {
            listed
                .iter()
                .position(|&id| id == ws.id)
                .unwrap_or(usize::MAX)
        });
        all
    }

    /// The live window for `saved`, if it has one that is not placed yet; it is placed now.
    fn claim(&mut self, saved: WindowId) -> Option<WindowId> {
        let live = *self.windows.get(&saved)?;
        self.claimed.insert(live).then_some(live)
    }

    // --- rebuild ---

    /// Replace every workspace with what the snapshot describes, then give each live output an
    /// active workspace and each live window the snapshot does not place a home.
    pub(super) fn rebuild(&mut self) {
        self.wm.workspaces.clear();
        self.wm.window_workspace.clear();
        for out in self.wm.outputs.values_mut() {
            out.workspaces.clear();
            out.workspace_grid.clear();
        }
        for win in self.wm.windows.values_mut() {
            win.flags.floating = false;
            win.flags.float_pinned = false;
            win.flags.fullscreen = false;
            win.z_stack_depth = 0;
            win.z_stack_home = None;
        }
        for saved_win in &self.snap.windows {
            let Some(&live_id) = self.windows.get(&saved_win.id) else {
                continue;
            };
            let remapped_home = saved_win
                .z_stack_home
                .and_then(|saved_home| self.windows.get(&saved_home).copied())
                .filter(|&live_home| {
                    live_home != live_id && self.wm.windows.contains_key(&live_home)
                });
            if let Some(win) = self.wm.windows.get_mut(&live_id) {
                win.z_stack_home = remapped_home;
            }
        }
        for saved in self.saved_workspaces() {
            self.rebuild_workspace(saved);
        }
        for output in self.live_outputs() {
            if let Some(buckets) = self.grid_buckets.remove(&output) {
                let mut grid = Vec::with_capacity(buckets.len());
                let mut flat = Vec::new();
                for mut row_entries in buckets.into_values() {
                    row_entries.sort_by_key(|&(col, seq, _)| (col, seq));
                    let row: Vec<WorkspaceId> =
                        row_entries.into_iter().map(|(_, _, id)| id).collect();
                    flat.extend_from_slice(&row);
                    grid.push(row);
                }
                if let Some(out) = self.wm.outputs.get_mut(&output) {
                    out.workspace_grid = grid;
                    out.workspaces = flat;
                }
            }
            self.rebuild_active(output);
        }
        self.house_the_rest();
    }

    /// Rebuild one saved workspace, unless it is one nobody would miss (unnamed, empty, unseen).
    fn rebuild_workspace(&mut self, saved: &WorkspaceSnapshot) {
        let mut strip = self.rebuild_strip(saved);
        let floating: Vec<(WindowId, WindowId)> = saved
            .floating
            .iter()
            .filter_map(|&id| Some((id, self.claim(id)?)))
            .collect();
        let was_active = || {
            let mut outputs = self.snap.outputs.iter();
            outputs.any(|o| o.active_workspace == saved.id)
        };
        if !saved.named && strip.is_empty() && floating.is_empty() && !was_active() {
            return;
        }

        let output = *self.outputs.get(&saved.output).unwrap_or(&self.primary);
        let fullscreen = saved
            .fullscreen_window
            .and_then(|id| self.windows.get(&id).copied())
            .filter(|&live| strip.find(live).is_some());
        if let Some(id) = fullscreen {
            let was_presented = saved.fullscreen_window.is_some_and(|saved_id| {
                self.snap
                    .windows
                    .iter()
                    .rfind(|w| w.id == saved_id)
                    .is_none_or(|w| w.fullscreen)
            });
            if was_presented {
                strip.focus_window(id);
            }
        }
        let view_offset = if saved.view_offset.is_finite() {
            saved.view_offset.max(0.0)
        } else {
            0.0
        };

        let id = WorkspaceId(self.wm.alloc_id());
        self.rebuilt.entry(saved.id).or_insert(id);
        for live in strip.windows() {
            self.wm.window_workspace.insert(live, id);
        }
        if !self.wm.outputs.contains_key(&output) {
            return;
        }
        let saved_out_rank = self
            .snap
            .outputs
            .iter()
            .position(|o| o.id == saved.output)
            .unwrap_or(usize::MAX);
        let (row_key, col_key) = if saved.grid_row.is_some() || saved.grid_col.is_some() {
            (saved.grid_row.unwrap_or(0), saved.grid_col.unwrap_or(0))
        } else {
            let next = self
                .next_legacy_row
                .entry((output, saved_out_rank))
                .or_insert(0);
            let r = *next;
            *next = next.saturating_add(1);
            (r, 0)
        };
        let seq = self.seq;
        self.seq = self.seq.saturating_add(1);
        self.grid_buckets
            .entry(output)
            .or_default()
            .entry((saved_out_rank, row_key))
            .or_default()
            .push((col_key, seq, id));

        let name = if saved.name.is_empty() {
            (row_key + 1).to_string()
        } else {
            saved.name.clone()
        };
        let mut ws = Workspace::new(id, name, output, Vec3::ZERO, Box::new(strip));
        ws.named = saved.named;
        ws.tags = saved.tags.clone();
        ws.view_offset = view_offset;
        ws.target_view_offset = view_offset;
        ws.fullscreen_window = fullscreen;
        ws.fullscreen_restore = fullscreen.map(|_| FullscreenRestore {
            saved_view_offset: view_offset,
            was_floating: false,
            was_float_pinned: false,
            keep_active_visible: true,
        });
        ws.floating = floating.iter().map(|&(_, live)| live).collect();
        self.wm.workspaces.insert(id, ws);

        for (saved_id, live) in floating {
            self.wm.window_workspace.insert(live, id);
            self.rebuild_floating(saved_id, live, output);
        }
    }

    /// The strip as its layout saved it, plus a column for each window it should hold and
    /// does not (all of them, in order, when the saved layout cannot be read).
    fn rebuild_strip(&mut self, saved: &WorkspaceSnapshot) -> StripLayout {
        let mut strip = StripLayout::new();
        if let Some(state) = &saved.layout_state {
            strip.load_state_remapped(state, &self.windows, &mut self.claimed);
        }
        for &id in &saved.windows {
            if let Some(live) = self.claim(id) {
                strip.add_column(live, strip.default_width, Some(strip.columns.len()), true);
            }
        }
        strip
    }

    /// Float `live` where `saved` was, else where it already floated, else centred.
    fn rebuild_floating(&mut self, saved: WindowId, live: WindowId, output: OutputId) {
        let area = self.wm.working_area(output);
        let out_size = self
            .wm
            .outputs
            .get(&output)
            .map_or((1280.0, 800.0), |o| o.logical_size);
        let saved_win = self.snap.windows.iter().rfind(|w| w.id == saved);
        let saved_rect = saved_win.map(|w| w.local_rect).filter(|r| {
            [r.x, r.y, r.width, r.height].iter().all(|v| v.is_finite())
                && r.width > 0.0
                && r.height > 0.0
        });
        let saved_pinned = saved_win.is_some_and(|w| w.float_pinned);
        let titlebar_height = self.wm.titlebar_height;
        let Some(win) = self.wm.windows.get_mut(&live) else {
            return;
        };
        win.flags.floating = true;
        win.flags.float_pinned = saved_pinned;
        let wanted = saved_rect.or(win.floating_rect);
        let (w, h) = wanted.map_or_else(
            || {
                (
                    area.width * FLOAT_DEFAULT_WIDTH_SHARE,
                    area.height * FLOAT_DEFAULT_HEIGHT_SHARE,
                )
            },
            |r| (r.width, r.height),
        );
        let (w, h) = WmState::fit_floating_size(win.constraints, w, h, out_size, titlebar_height);
        let (x, y) = wanted.map_or_else(
            || {
                let c = area.center();
                (c.x - w / 2.0, c.y - h / 2.0)
            },
            |r| (r.x, r.y),
        );
        let (x, y) = WmState::clamp_floating_origin(x, y, w, h, area);
        win.floating_rect = Some(Rect2D::new(x, y, w, h));
    }

    /// Show on `output` the workspace it showed when saved, else its first (a fresh one when the
    /// snapshot left it none).
    fn rebuild_active(&mut self, output: OutputId) {
        let saved = self.shown.get(&output).copied();
        let wanted = saved.and_then(|o| self.rebuilt.get(&o.active_workspace).copied());
        let none = |o: &Output| o.workspaces.is_empty();
        let fresh = self
            .wm
            .outputs
            .get(&output)
            .is_some_and(none)
            .then(|| self.wm.new_workspace(output, "1".to_owned(), false));
        let Some(out) = self.wm.outputs.get_mut(&output) else {
            return;
        };
        if let Some(id) = fresh {
            out.workspaces.push(id);
            out.workspace_grid.push(vec![id]);
        }
        out.active_workspace = wanted
            .filter(|ws| out.workspaces.contains(ws))
            .unwrap_or(out.workspaces[0]);
        if let Some(saved) = saved {
            out.overview = saved.overview;
            out.overview_fit_all = false;
        }
    }

    /// Put every live window the snapshot did not place on the primary output's active strip.
    fn house_the_rest(&mut self) {
        let home = self.wm.outputs[&self.primary].active_workspace;
        let input = self.wm.layout_input(self.primary);
        let Some(ws) = self.wm.workspaces.get_mut(&home) else {
            return;
        };
        for &id in self.wm.windows.keys() {
            if self.claimed.insert(id) {
                let near = ws.layout.active_window();
                let activate = ws.layout.is_empty();
                let vo = ws.target_view_offset;
                ws.layout.insert_split_window(
                    id,
                    near,
                    SplitPlacement::Default,
                    input,
                    vo,
                    activate,
                );
                self.wm.window_workspace.insert(id, home);
            }
        }
    }

    // --- normalise ---

    /// Settle the rebuilt state: focus, what changed for the host, dynamic workspaces, and views
    /// refitted so no surviving window is left scrolled off-screen.
    pub(super) fn normalise(mut self) {
        self.wm.resize_drag.clear();
        self.wm.seat.output_focus.clear();
        let focus = self.restore_focus();
        self.wm.projection = self.snap.projection;
        self.announce();
        let focus_fx = self.wm.update_focus_state(focus);
        for output in self.live_outputs() {
            if let Some(out) = self.wm.outputs.get_mut(&output) {
                out.pinned_layout_insets = None;
            }
            self.wm.sync_pinned_layout_insets(output);
            self.wm.normalize_workspaces(output);
            if let Some(win) = self
                .wm
                .outputs
                .get(&output)
                .and_then(|o| self.wm.workspaces.get(&o.active_workspace))
                .and_then(Workspace::focus_target)
            {
                self.wm.seat.output_focus.insert(output, win);
            }
        }
        self.wm.snapshot_outgoing_output_focus();
        let workspaces: Vec<WorkspaceId> = self.wm.workspaces.keys().copied().collect();
        for id in workspaces {
            self.wm.update_view_target(id);
            if let Some(ws) = self.wm.workspaces.get_mut(&id) {
                ws.view_offset = ws.target_view_offset;
                if let Some(restore) = ws.fullscreen_restore.as_mut() {
                    restore.saved_view_offset = ws.view_offset;
                }
            }
        }
        self.wm.relayout_all();
        self.wm.push_effect_opt(focus_fx);
    }

    /// The window to focus, its workspace made active: the saved one when it is still here, else
    /// what the primary output's active workspace would focus.
    fn restore_focus(&mut self) -> Option<WindowId> {
        let saved = self.snap.focused_window;
        let focus = saved.and_then(|id| self.windows.get(&id).copied());
        let home = focus.and_then(|id| self.wm.window_workspace.get(&id).copied());
        let target = home.unwrap_or(self.wm.outputs[&self.primary].active_workspace);
        let ws = self.wm.workspaces.get_mut(&target)?;
        self.wm.seat.active_output = Some(ws.output);
        let Some(id) = focus.filter(|_| home.is_some()) else {
            return ws.focus_target();
        };
        if !ws.floating.contains(&id) {
            ws.layout.focus_window(id);
        }
        if let Some(out) = self.wm.outputs.get_mut(&ws.output) {
            out.active_workspace = target;
        }
        Some(id)
    }

    /// Tell the host which outputs now show another projection, overview or workspace.
    fn announce(&mut self) {
        let (projection, outputs) = &self.before;
        let (wm, effects) = (&*self.wm, &mut Vec::new());
        if wm.projection != *projection {
            effects.extend(
                wm.outputs
                    .keys()
                    .map(|&output| WmEffect::ProjectionChanged {
                        output,
                        projection: wm.projection,
                    }),
            );
        }
        for (&output, out) in &wm.outputs {
            let was = outputs.get(&output);
            if was.map(|o| o.overview) != Some(out.overview) {
                effects.push(WmEffect::OverviewChanged {
                    output,
                    overview: out.overview,
                });
            }
            if was.map(|o| o.active_workspace) != Some(out.active_workspace) {
                effects.push(WmEffect::WorkspaceChanged {
                    output,
                    workspace: out.active_workspace,
                });
            }
        }
        self.wm.effects.append(effects);
    }

    fn live_outputs(&self) -> Vec<OutputId> {
        self.wm.outputs.keys().copied().collect()
    }
}
