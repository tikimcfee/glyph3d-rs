//! Production formal verification suite for `glyph-wm` (`WmState`, `StripLayout`, `WmSnapshot`).
//!
//! Exercises the `glyph-verify` + `glyph-sim` stack against real `glyph-wm` code:
//! 1. Exhaustive BFS safety, certified `Symmetric` folding, Tarjan SCC fairness liveness, and
//!    exact `Snapshot` SUT refinement directly against live `WmState` (delegating refusal guards
//!    to `WmState` itself).
//! 2. Deterministic `Tape` + `SwarmMask` + `ReachTracker` multi-verb fuzzing across `WmAction`
//!    verbs, multi-output window migration & removal, layer surfaces, resize drags, ray hit tests,
//!    floating clamping, and v1 JSON snapshot fidelity round-trips.
//! 3. Pure `StripLayout` ShortLex-shrinking PBT for non-overlap, monotonic columns, coupled
//!    column & stack seam geometry conservation/floors, and `save_state`/`load_state` equivalence.
//! 4. `SimFs` 512 B crash-tear durability proof for atomic `WmSnapshot` JSON persistence driven
//!    directly by `glyph_verify::Tape` via the `glyph-verify/sim` `ChoiceSource` bridge.
//! 5. Fail-first `break_gate` counterfactual checks exercising model-checker, SUT-refinement,
//!    `SimFs` crash-tear, and live-oracle fault detection with pinned `FailureKind`s.

use std::collections::{BTreeMap, BTreeSet};

use glam::{Vec2, Vec3};
use glyph_sim::{run_cut_sweep, OpenHow, SimFs, SimFsFaults};
use glyph_verify::{
    assert_all_break, breaks, check, render_statechart, simulate, spec, swarm_mask, BreakOptions,
    ExploreOptions, FailureId, FailureKind, Fairness, LivenessOptions, Model, Named, Proof,
    Property, ReachKind, ReachTracker, RefineOptions, Refused, Snapshot, Sut, SwarmMask, Symmetric,
    Tape, Temporal, TrialOptions, Witness,
};
use glyph_wm::state::FLOAT_MIN_VISIBLE_PX;
use glyph_wm::{
    CameraProjection, ColumnWidth, Direction, Display, HitTarget, KeyboardInteractivity,
    LayerAnchor, LayerZ, LayoutEngine, LayoutInput, OutputId, PlacedPane, Ray3D, Rect2D, Seat,
    Side, SizeConstraints, SplitPlacement, StripLayout, SurfaceId, WindowId, WindowSpec, WmAction,
    WmEffect, WmSnapshot, WmState, WorkspaceId, MIN_SPLIT_COL_PX, MIN_STACK_ROW_PX,
};

// ── Shared 15-point live `WmState` structural & geometric invariant oracle ───────────────────────

fn rect_is_finite_non_neg(r: Rect2D) -> bool {
    r.x.is_finite()
        && r.y.is_finite()
        && r.width.is_finite()
        && r.height.is_finite()
        && r.width >= 0.0
        && r.height >= 0.0
}

fn rects_strictly_overlap(a: Rect2D, b: Rect2D, eps: f32) -> bool {
    let x_overlap = a.x + eps < b.x + b.width && b.x + eps < a.x + a.width;
    let y_overlap = a.y + eps < b.y + b.height && b.y + eps < a.y + a.height;
    x_overlap && y_overlap
}

fn check_wm_invariants(wm: &WmState) -> Result<(), String> {
    // 1. Output & 2D workspace-grid consistency.
    let mut owned_workspaces = BTreeSet::new();
    for (&oid, out) in &wm.outputs {
        if out.id != oid {
            return Err(format!("output id mismatch: key {oid:?} vs {:?}", out.id));
        }
        if !out.logical_size.0.is_finite()
            || !out.logical_size.1.is_finite()
            || out.logical_size.0 <= 0.0
            || out.logical_size.1 <= 0.0
        {
            return Err(format!(
                "invalid output logical_size: {:?}",
                out.logical_size
            ));
        }
        let wa = wm.working_area(oid);
        if !rect_is_finite_non_neg(wa) {
            return Err(format!("non-finite working area on {oid:?}: {wa:?}"));
        }
        let flattened: Vec<WorkspaceId> = out.workspace_grid.iter().flatten().copied().collect();
        if flattened != out.workspaces {
            return Err(format!(
                "output {oid:?} workspace_grid flatten {flattened:?} != workspaces {:?}",
                out.workspaces
            ));
        }
        if !out.workspaces.contains(&out.active_workspace) {
            return Err(format!(
                "output {oid:?} active_workspace {:?} not in {:?}",
                out.active_workspace, out.workspaces
            ));
        }
        for (r, row) in out.workspace_grid.iter().enumerate() {
            for (c, &ws_id) in row.iter().enumerate() {
                if !owned_workspaces.insert(ws_id) {
                    return Err(format!("duplicate workspace {ws_id:?} across grids"));
                }
                let Some(ws) = wm.workspaces.get(&ws_id) else {
                    return Err(format!(
                        "output {oid:?} references missing workspace {ws_id:?}"
                    ));
                };
                if ws.output != oid || ws.grid_row != r || ws.grid_col != c {
                    return Err(format!(
                        "workspace {ws_id:?} coords ({:?}, {}, {}) != ({oid:?}, {r}, {c})",
                        ws.output, ws.grid_row, ws.grid_col
                    ));
                }
            }
        }
    }
    if owned_workspaces.len() != wm.workspaces.len() {
        return Err(format!(
            "orphaned workspaces: map has {}, grids own {}",
            wm.workspaces.len(),
            owned_workspaces.len()
        ));
    }

    // 2. Window, window_workspace, and surface_window exact bijections.
    if wm.windows.len() != wm.window_workspace.len() {
        return Err(format!(
            "windows ({}) != window_workspace ({})",
            wm.windows.len(),
            wm.window_workspace.len()
        ));
    }
    if wm.windows.len() != wm.surface_window.len() {
        return Err(format!(
            "windows ({}) != surface_window ({})",
            wm.windows.len(),
            wm.surface_window.len()
        ));
    }
    for (&wid, win) in &wm.windows {
        if win.id != wid {
            return Err(format!("window id mismatch: key {wid:?} vs {:?}", win.id));
        }
        let Some(&ws_id) = wm.window_workspace.get(&wid) else {
            return Err(format!("window {wid:?} missing from window_workspace"));
        };
        if !wm.workspaces.contains_key(&ws_id) {
            return Err(format!(
                "window {wid:?} points to missing workspace {ws_id:?}"
            ));
        }
        if wm.surface_window.get(&win.surface) != Some(&wid) {
            return Err(format!("surface_window[{:?}] != {wid:?}", win.surface));
        }
        if !rect_is_finite_non_neg(win.local_rect) {
            return Err(format!(
                "window {wid:?} non-finite local_rect: {:?}",
                win.local_rect
            ));
        }
        if !win.pose.translation.is_finite()
            || !win.bounds.width.is_finite()
            || !win.bounds.height.is_finite()
            || !win.bounds.depth.is_finite()
        {
            return Err(format!("window {wid:?} non-finite 3D pose/bounds"));
        }
    }

    // 3. Per-workspace exact partition (tiled ⊔ floating == assigned windows), fullscreen, and
    //    floating flag parity.
    let mut accounted_windows = BTreeSet::new();
    for (&ws_id, ws) in &wm.workspaces {
        if !ws.view_offset.is_finite() || !ws.target_view_offset.is_finite() {
            return Err(format!(
                "workspace {ws_id:?} non-finite view offsets: {} / {}",
                ws.view_offset, ws.target_view_offset
            ));
        }
        let tiled = ws.layout.windows();
        let mut ws_set = BTreeSet::new();
        for &w in &tiled {
            if !ws_set.insert(w) {
                return Err(format!("duplicate tiled window {w:?} in {ws_id:?}"));
            }
            if wm.window_workspace.get(&w) != Some(&ws_id) {
                return Err(format!("tiled window {w:?} not assigned to {ws_id:?}"));
            }
            let win = wm
                .windows
                .get(&w)
                .ok_or_else(|| format!("tiled window {w:?} missing from wm.windows"))?;
            if win.flags.floating {
                return Err(format!("tiled window {w:?} has flags.floating == true"));
            }
        }
        for &w in &ws.floating {
            if !ws_set.insert(w) {
                return Err(format!(
                    "window {w:?} duplicated between tiled and floating (or twice in floating) in {ws_id:?}"
                ));
            }
            if wm.window_workspace.get(&w) != Some(&ws_id) {
                return Err(format!("floating window {w:?} not assigned to {ws_id:?}"));
            }
            let win = wm
                .windows
                .get(&w)
                .ok_or_else(|| format!("floating window {w:?} missing from wm.windows"))?;
            if !win.flags.floating {
                return Err(format!("floating window {w:?} has flags.floating == false"));
            }
        }
        let presented = ws
            .fullscreen_window
            .filter(|&fw| ws.layout.active_window() == Some(fw));
        if let Some(fw) = ws.fullscreen_window {
            if !tiled.contains(&fw) || ws.floating.contains(&fw) {
                return Err(format!(
                    "fullscreen window {fw:?} in {ws_id:?} is not tiled (or is floating)"
                ));
            }
            if !wm.windows.contains_key(&fw) {
                return Err(format!("fullscreen window {fw:?} missing"));
            }
        }
        for &w in &ws_set {
            let win = &wm.windows[&w];
            let expect_fs = presented == Some(w);
            if win.flags.fullscreen != expect_fs {
                return Err(format!(
                    "window {w:?} flags.fullscreen ({}) != presented ({expect_fs}) in {ws_id:?}",
                    win.flags.fullscreen
                ));
            }
            if !accounted_windows.insert(w) {
                return Err(format!("window {w:?} present in multiple workspaces"));
            }
        }
    }
    if accounted_windows.len() != wm.windows.len() {
        return Err(format!(
            "workspace partition covers {} windows, but wm.windows has {}",
            accounted_windows.len(),
            wm.windows.len()
        ));
    }

    // 4. Seat focus uniqueness, active-workspace liveness, and bounded focus history.
    if let Some(active_out) = wm.seat.active_output {
        if !wm.outputs.contains_key(&active_out) {
            return Err(format!("seat.active_output {active_out:?} does not exist"));
        }
    }
    if wm.seat.focus_history.len() > Seat::HISTORY_CAP {
        return Err(format!(
            "focus_history len {} > HISTORY_CAP {}",
            wm.seat.focus_history.len(),
            Seat::HISTORY_CAP
        ));
    }
    let mut hist_seen = BTreeSet::new();
    for &hw in &wm.seat.focus_history {
        if !hist_seen.insert(hw) {
            return Err(format!("duplicate {hw:?} in seat.focus_history"));
        }
        if !wm.windows.contains_key(&hw) {
            return Err(format!("dead window {hw:?} leaked in seat.focus_history"));
        }
    }
    if let Some(fw) = wm.seat.keyboard_focus {
        if !wm.windows.contains_key(&fw) {
            return Err(format!("seat.keyboard_focus {fw:?} is dead"));
        }
    }
    let focused_flagged: Vec<WindowId> = wm
        .windows
        .values()
        .filter(|w| w.flags.focused)
        .map(|w| w.id)
        .collect();
    let expected_focused: Vec<WindowId> = wm.seat.keyboard_focus.into_iter().collect();
    if focused_flagged != expected_focused {
        return Err(format!(
            "flags.focused windows {focused_flagged:?} != seat.keyboard_focus {expected_focused:?}"
        ));
    }

    // 5. Resize-drag hygiene: `flags.resizing` must match `wm.is_window_resizing(w)` on every window!
    for (&wid, win) in &wm.windows {
        let active = wm.is_window_resizing(wid);
        if win.flags.resizing != active {
            return Err(format!(
                "window {wid:?} flags.resizing ({}) != is_window_resizing ({active})",
                win.flags.resizing
            ));
        }
    }

    // 6. Split gutters must be finite and positive-sized on every output; front-on ray cast on
    //    the focused window's own output must only hit live objects with finite coordinates, and
    //    must never return `HitTarget::Empty` when unobstructed in Ortho on the active workspace.
    for &oid in wm.outputs.keys() {
        for g in wm.split_gutters(oid) {
            if !rect_is_finite_non_neg(g.rect) || g.rect.width <= 0.0 || g.rect.height <= 0.0 {
                return Err(format!("degenerate split gutter on {oid:?}: {g:?}"));
            }
        }
    }
    if let Some(fw) = wm.focused_window() {
        if let (Some(win), Some(&ws_id)) = (wm.windows.get(&fw), wm.window_workspace.get(&fw)) {
            if let Some(ws) = wm.workspaces.get(&ws_id) {
                let oid = ws.output;
                if win.visible && win.local_rect.width > 2.0 && win.local_rect.height > 2.0 {
                    let center = win.pose.translation
                        + Vec3::new(
                            win.bounds.width.min(win.local_rect.width) * 0.5,
                            -win.bounds.height.min(win.local_rect.height) * 0.5,
                            100.0,
                        );
                    let hit = wm.hit_test_ray(oid, Ray3D::new(center, Vec3::NEG_Z));
                    match hit.target {
                        HitTarget::Window(hw) | HitTarget::Chrome(hw, _) => {
                            if !wm.windows.contains_key(&hw) {
                                return Err(format!("hit_test_ray hit dead window {hw:?}"));
                            }
                            if !hit.local_pos.is_finite() || !hit.distance.is_finite() {
                                return Err(format!(
                                    "hit_test_ray returned non-finite hit: {hit:?}"
                                ));
                            }
                        }
                        HitTarget::Layer(lid) => {
                            if !wm.layers.contains_key(&lid) {
                                return Err(format!("hit_test_ray hit dead layer {lid:?}"));
                            }
                        }
                        HitTarget::Empty => {
                            let active_ortho_unobstructed =
                                wm.outputs.get(&oid).is_some_and(|o| {
                                    o.active_workspace == ws_id
                                        && !o.overview
                                        && wm.projection == CameraProjection::Ortho
                                }) && wm.layers.values().all(|l| l.output != oid || !l.visible);
                            if active_ortho_unobstructed {
                                return Err(format!(
                                    "hit_test_ray returned Empty for visible focused window {fw:?} center {center:?} on active Ortho output {oid:?}"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

fn check_strip_layout_invariants(
    strip: &StripLayout,
    input: LayoutInput,
    expected_windows: &BTreeSet<WindowId>,
) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for (ci, col) in strip.columns.iter().enumerate() {
        if col.panes.is_empty() {
            return Err(format!("column {ci} is empty"));
        }
        if col.active >= col.panes.len() {
            return Err(format!(
                "column {ci} active {} >= len {}",
                col.active,
                col.panes.len()
            ));
        }
        for p in &col.panes {
            if !seen.insert(p.id) {
                return Err(format!("duplicate window {:?} in StripLayout", p.id));
            }
        }
    }
    if &seen != expected_windows {
        return Err(format!(
            "StripLayout window set {seen:?} != expected {expected_windows:?}"
        ));
    }
    if strip.columns.is_empty() && strip.active_pane().is_some() {
        return Err("empty StripLayout reported Some(active_pane)".to_owned());
    }
    if !strip.columns.is_empty() && strip.active_pane().is_none() {
        return Err("non-empty StripLayout reported None active_pane".to_owned());
    }

    let view = (input.working_area.width, input.working_area.height);
    let placed = strip.place(view, input.gap, input.pad);
    if placed.len() != expected_windows.len() {
        return Err(format!(
            "placed len {} != expected {}",
            placed.len(),
            expected_windows.len()
        ));
    }

    // Check finite positive rects and zero pairwise overlap among shown panes.
    let shown: Vec<&PlacedPane> = placed.iter().filter(|p| p.shown).collect();
    for p in &placed {
        if !rect_is_finite_non_neg(p.rect) || p.rect.width <= 0.0 || p.rect.height <= 0.0 {
            return Err(format!("degenerate placed pane {p:?}"));
        }
    }
    for i in 0..shown.len() {
        for j in (i + 1)..shown.len() {
            if rects_strictly_overlap(shown[i].rect, shown[j].rect, 0.25) {
                return Err(format!(
                    "overlapping shown panes {:?} ({:?}) and {:?} ({:?})",
                    shown[i].id, shown[i].rect, shown[j].id, shown[j].rect
                ));
            }
        }
    }

    // Check strictly monotonic column spans `(left_edge, width)`.
    let spans = strip.column_spans(view.0, input.gap, input.pad);
    if spans.len() != strip.columns.len() {
        return Err("column_spans len != columns len".to_owned());
    }
    for w in spans.windows(2) {
        let right0 = w[0].0 + w[0].1;
        if w[0].0 >= w[1].0 || right0 > w[1].0 + 0.05 {
            return Err(format!(
                "non-monotonic column spans: {:?} then {:?}",
                w[0], w[1]
            ));
        }
    }

    // Check tabbed column visibility exactness.
    let shown_map: BTreeMap<WindowId, bool> = placed.iter().map(|p| (p.id, p.shown)).collect();
    for col in &strip.columns {
        if col.display == Display::Tabbed {
            let active_id = col.panes[col.active].id;
            for p in &col.panes {
                let want = p.id == active_id;
                if shown_map.get(&p.id) != Some(&want) {
                    return Err(format!(
                        "tabbed pane {:?} shown={:?} != expected {want}",
                        p.id,
                        shown_map.get(&p.id)
                    ));
                }
            }
        }
    }

    // Check JSON layout_state save/restore round-trip preserves exact placement!
    if let Some(saved) = strip.save_state() {
        let mut restored = StripLayout::new();
        for &id in expected_windows {
            restored.add_column(id, ColumnWidth::Proportion(0.5), None, true);
        }
        assert!(
            restored.load_state(&saved),
            "StripLayout::load_state failed on freshly saved state"
        );
        let placed2 = restored.place(view, input.gap, input.pad);
        if placed.len() != placed2.len() {
            return Err("restored StripLayout placed len mismatch".to_owned());
        }
        for (a, b) in placed.iter().zip(&placed2) {
            if a.id != b.id
                || a.shown != b.shown
                || (a.rect.x - b.rect.x).abs() > 1e-2
                || (a.rect.y - b.rect.y).abs() > 1e-2
                || (a.rect.width - b.rect.width).abs() > 1e-2
                || (a.rect.height - b.rect.height).abs() > 1e-2
            {
                return Err(format!("restore_state drifted: {a:?} vs {b:?}"));
            }
        }
    }

    Ok(())
}

// ── 1. Exhaustive BFS + Certified Symmetry + Tarjan SCC Liveness + Live `WmState` Refinement ──

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct SlotState {
    present: bool,
    ws: u8, // 0 or 1
    floating: bool,
    fullscreen: bool,
    resizing: bool,
}

impl SlotState {
    const EMPTY: Self = Self {
        present: false,
        ws: 0,
        floating: false,
        fullscreen: false,
        resizing: false,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct WmKernelState {
    active_ws: u8, // 0 or 1
    focused: Option<u8>,
    /// Per-workspace remembered active slot (mirrors `StripLayout::active_window` / top floating),
    /// preserving exact `(slot 0 <-> slot 1)` symmetry!
    ws_active: [Option<u8>; 2],
    slots: [SlotState; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum WmKernelAct {
    Open(u8),
    Close(u8),
    ToggleFloat(u8),
    ToggleFullscreen(u8),
    SwitchWs,
    BeginResizeSeam,
    EndResize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WmPred {
    NoActiveResize,
    Ws0FullscreenActive,
    Ws0FullscreenInactive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WmLaw {
    EndResize,
    ToggleFullscreen0,
    ToggleFullscreen1,
    SwitchWs,
}

#[derive(Clone, Copy, Default)]
struct WmKernelModel {
    bug_dangling_focus: bool,
    bug_drop_end_resize: bool,
    bug_allow_floating_fullscreen: bool,
}

impl WmKernelModel {
    fn fallback_focus(slots: &[SlotState; 2], ws: u8, remembered: Option<u8>) -> Option<u8> {
        // Mirror `Workspace::focus_target`: prefer remembered tiled window, else any remaining
        // tiled window (unique when <= 2 slots total!), else floating window on `ws`.
        if let Some(r) = remembered {
            let s = slots[r as usize];
            if s.present && s.ws == ws && !s.floating {
                return Some(r);
            }
        }
        (0..2u8)
            .find(|&i| {
                let s = slots[i as usize];
                s.present && s.ws == ws && !s.floating
            })
            .or_else(|| {
                if let Some(r) = remembered {
                    let s = slots[r as usize];
                    if s.present && s.ws == ws && s.floating {
                        return Some(r);
                    }
                }
                (0..2u8).find(|&i| {
                    let s = slots[i as usize];
                    s.present && s.ws == ws && s.floating
                })
            })
    }

    fn clear_all_resizing(slots: &mut [SlotState; 2]) {
        for s in slots.iter_mut() {
            s.resizing = false;
        }
    }

    fn tiled_count_on(slots: &[SlotState; 2], ws: u8) -> usize {
        slots
            .iter()
            .filter(|s| s.present && s.ws == ws && !s.floating)
            .count()
    }

    fn has_presented_fullscreen(slots: &[SlotState; 2], ws: u8, focused: Option<u8>) -> bool {
        focused.is_some_and(|f| {
            let s = slots[f as usize];
            s.present && s.ws == ws && s.fullscreen
        })
    }
}

impl Model<WmKernelState, WmKernelAct> for WmKernelModel {
    fn init(&self, out: &mut Vec<WmKernelState>) {
        out.push(WmKernelState {
            active_ws: 0,
            focused: None,
            ws_active: [None, None],
            slots: [SlotState::EMPTY; 2],
        });
    }

    fn actions(&self, _s: &WmKernelState, out: &mut Vec<WmKernelAct>) {
        out.push(WmKernelAct::Open(0));
        out.push(WmKernelAct::Open(1));
        out.push(WmKernelAct::Close(0));
        out.push(WmKernelAct::Close(1));
        out.push(WmKernelAct::ToggleFloat(0));
        out.push(WmKernelAct::ToggleFloat(1));
        out.push(WmKernelAct::ToggleFullscreen(0));
        out.push(WmKernelAct::ToggleFullscreen(1));
        out.push(WmKernelAct::SwitchWs);
        out.push(WmKernelAct::BeginResizeSeam);
        out.push(WmKernelAct::EndResize);
    }

    fn step(&self, s: &WmKernelState, a: &WmKernelAct) -> Option<WmKernelState> {
        let mut next = *s;
        match *a {
            WmKernelAct::Open(slot) => {
                if next.slots[slot as usize].present {
                    return None;
                }
                // Opening a new tiled window moves strip focus to `slot` (so any remembered
                // `fullscreen` window on this workspace stays remembered while no longer
                // presented until strip focus returns to it).
                next.slots[slot as usize] = SlotState {
                    present: true,
                    ws: next.active_ws,
                    floating: false,
                    fullscreen: false,
                    resizing: false,
                };
                next.ws_active[next.active_ws as usize] = Some(slot);
                next.focused = Some(slot);
                Some(next)
            }
            WmKernelAct::Close(slot) => {
                let closed = next.slots[slot as usize];
                if !closed.present {
                    return None;
                }
                if closed.resizing {
                    Self::clear_all_resizing(&mut next.slots);
                }
                next.slots[slot as usize] = SlotState::EMPTY;
                let ws_idx = closed.ws as usize;
                if next.ws_active[ws_idx] == Some(slot) {
                    next.ws_active[ws_idx] = Self::fallback_focus(&next.slots, closed.ws, None);
                }
                if !self.bug_dangling_focus && next.focused == Some(slot) {
                    next.focused = next.ws_active[next.active_ws as usize];
                }
                Some(next)
            }
            WmKernelAct::ToggleFloat(slot) => {
                let cur = next.slots[slot as usize];
                if !cur.present || cur.ws != next.active_ws || next.focused != Some(slot) {
                    return None;
                }
                if cur.resizing {
                    Self::clear_all_resizing(&mut next.slots);
                }
                let becoming_float = !cur.floating;
                next.slots[slot as usize].floating = becoming_float;
                if becoming_float && !self.bug_allow_floating_fullscreen {
                    next.slots[slot as usize].fullscreen = false;
                }
                // When toggling the only tiled window to floating, `ws_active` tracks the active
                // window (which remains `slot` if no other tiled window exists, or the remaining
                // tiled window takes strip active on SwitchWs).
                next.ws_active[next.active_ws as usize] =
                    Self::fallback_focus(&next.slots, next.active_ws, Some(slot));
                Some(next)
            }
            WmKernelAct::ToggleFullscreen(slot) => {
                let cur = next.slots[slot as usize];
                if !cur.present || cur.ws != next.active_ws || next.focused != Some(slot) {
                    return None;
                }
                let becoming_fs = !cur.fullscreen;
                if becoming_fs {
                    for sl in &mut next.slots {
                        if sl.present && sl.ws == next.active_ws {
                            sl.fullscreen = false;
                            if sl.resizing {
                                sl.resizing = false;
                            }
                        }
                    }
                    if !self.bug_allow_floating_fullscreen {
                        next.slots[slot as usize].floating = false;
                    }
                    next.slots[slot as usize].fullscreen = true;
                    next.ws_active[next.active_ws as usize] = Some(slot);
                } else {
                    next.slots[slot as usize].fullscreen = false;
                }
                Some(next)
            }
            WmKernelAct::SwitchWs => {
                next.active_ws = 1 - next.active_ws;
                let remembered = next.ws_active[next.active_ws as usize];
                next.focused = Self::fallback_focus(&next.slots, next.active_ws, remembered);
                next.ws_active[next.active_ws as usize] = next.focused;
                Some(next)
            }
            WmKernelAct::BeginResizeSeam => {
                if Self::has_presented_fullscreen(&next.slots, next.active_ws, next.focused) {
                    return None;
                }
                if Self::tiled_count_on(&next.slots, next.active_ws) < 2 {
                    return None;
                }
                if next.slots.iter().all(|sl| !sl.present || sl.resizing) {
                    return None;
                }
                for sl in &mut next.slots {
                    if sl.present && sl.ws == next.active_ws && !sl.floating {
                        sl.resizing = true;
                    }
                }
                Some(next)
            }
            WmKernelAct::EndResize => {
                if self.bug_drop_end_resize || !next.slots.iter().any(|sl| sl.resizing) {
                    return None;
                }
                Self::clear_all_resizing(&mut next.slots);
                Some(next)
            }
        }
    }

    fn check(&self, s: &WmKernelState, out: &mut Vec<FailureId>) {
        if let Some(f) = s.focused {
            let sl = s.slots[f as usize];
            if !sl.present || sl.ws != s.active_ws {
                out.push(FailureId::custom("focus", "dangling_focus"));
            }
        } else if s.slots.iter().any(|sl| sl.present && sl.ws == s.active_ws) {
            out.push(FailureId::custom("focus", "missing_focus_on_nonempty_ws"));
        }
        for ws in 0..2u8 {
            let fs_count = s
                .slots
                .iter()
                .filter(|sl| sl.present && sl.ws == ws && sl.fullscreen)
                .count();
            if fs_count > 1 {
                out.push(FailureId::custom("fullscreen", "duplicate_fullscreen"));
            }
        }
        for sl in &s.slots {
            if !sl.present && (sl.floating || sl.fullscreen || sl.resizing) {
                out.push(FailureId::custom("slot", "ghost_flags_on_closed_slot"));
            }
            if sl.present && sl.floating && sl.fullscreen {
                out.push(FailureId::custom("fullscreen", "fullscreen_floating"));
            }
        }
    }
}

impl Symmetric<WmKernelState> for WmKernelModel {
    fn canonical(&self, s: &WmKernelState) -> WmKernelState {
        // Canonicalize slot symmetry (0 <-> 1) across slots, focused, and per-ws active slot.
        let swapped = WmKernelState {
            active_ws: s.active_ws,
            focused: s.focused.map(|f| 1 - f),
            ws_active: [s.ws_active[0].map(|f| 1 - f), s.ws_active[1].map(|f| 1 - f)],
            slots: [s.slots[1], s.slots[0]],
        };
        if (s.slots, s.focused, s.ws_active) <= (swapped.slots, swapped.focused, swapped.ws_active)
        {
            *s
        } else {
            swapped
        }
    }
}

impl Named<WmKernelAct> for WmKernelModel {
    fn action_name(&self, a: &WmKernelAct) -> String {
        match a {
            WmKernelAct::Open(i) => format!("open_{i}"),
            WmKernelAct::Close(i) => format!("close_{i}"),
            WmKernelAct::ToggleFloat(i) => format!("toggle_float_{i}"),
            WmKernelAct::ToggleFullscreen(i) => format!("toggle_fullscreen_{i}"),
            WmKernelAct::SwitchWs => "switch_ws".to_owned(),
            WmKernelAct::BeginResizeSeam => "begin_resize_seam".to_owned(),
            WmKernelAct::EndResize => "end_resize".to_owned(),
        }
    }
}

impl Temporal<WmKernelState, WmKernelAct, WmPred, WmLaw> for WmKernelModel {
    fn holds(&self, p: &WmPred, s: &WmKernelState) -> bool {
        let ws0_presented = s.ws_active[0].is_some_and(|f| {
            let sl = s.slots[f as usize];
            sl.present && sl.ws == 0 && sl.fullscreen
        });
        match p {
            WmPred::NoActiveResize => s.slots.iter().all(|sl| !sl.resizing),
            WmPred::Ws0FullscreenActive => ws0_presented,
            WmPred::Ws0FullscreenInactive => !ws0_presented,
        }
    }

    fn law(&self, a: &WmKernelAct) -> Option<WmLaw> {
        match a {
            WmKernelAct::EndResize => Some(WmLaw::EndResize),
            WmKernelAct::ToggleFullscreen(0) => Some(WmLaw::ToggleFullscreen0),
            WmKernelAct::ToggleFullscreen(1) => Some(WmLaw::ToggleFullscreen1),
            WmKernelAct::SwitchWs => Some(WmLaw::SwitchWs),
            _ => None,
        }
    }

    fn law_bit(&self, l: &WmLaw) -> u8 {
        match l {
            WmLaw::EndResize => 0,
            WmLaw::ToggleFullscreen0 => 1,
            WmLaw::ToggleFullscreen1 => 2,
            WmLaw::SwitchWs => 3,
        }
    }
}

/// Real `WmState` SUT wrapper with exact deterministic `Snapshot` replay for `Spec::refine_out`.
struct RealWmSut {
    wm: WmState,
    ws_ids: [WorkspaceId; 2],
    slot_win: [Option<WindowId>; 2],
    next_surf: u64,
    history: Vec<WmKernelAct>,
    bug_ignore_toggle_float: bool,
}

impl RealWmSut {
    fn new(bug_ignore_toggle_float: bool) -> Self {
        let mut sut = Self {
            wm: WmState::new(),
            ws_ids: [WorkspaceId(0), WorkspaceId(0)],
            slot_win: [None, None],
            next_surf: 1,
            history: Vec::new(),
            bug_ignore_toggle_float,
        };
        sut.reset();
        sut
    }

    fn project_kernel(&self) -> WmKernelState {
        let active_ws_id = self.wm.active_workspace().expect("active workspace");
        let active_ws = u8::from(active_ws_id == self.ws_ids[1]);
        let mut slots = [SlotState::EMPTY; 2];
        for (slot_out, &wid_opt) in slots.iter_mut().zip(&self.slot_win) {
            if let Some(wid) = wid_opt {
                let win = &self.wm.windows[&wid];
                let ws_id = self.wm.window_workspace[&wid];
                let remembered_fs = self.wm.workspaces[&ws_id].fullscreen_window == Some(wid);
                *slot_out = SlotState {
                    present: true,
                    ws: u8::from(ws_id == self.ws_ids[1]),
                    floating: win.flags.floating,
                    fullscreen: remembered_fs,
                    resizing: win.flags.resizing,
                };
            }
        }
        let slot_of = |wid: WindowId| -> u8 {
            if self.slot_win[0] == Some(wid) {
                0
            } else if self.slot_win[1] == Some(wid) {
                1
            } else {
                panic!("unknown window {wid:?}")
            }
        };
        let focused = self.wm.focused_window().map(slot_of);
        let ws_active = [
            self.wm.workspaces[&self.ws_ids[0]]
                .layout
                .active_window()
                .or_else(|| self.wm.workspaces[&self.ws_ids[0]].floating.last().copied())
                .map(slot_of),
            self.wm.workspaces[&self.ws_ids[1]]
                .layout
                .active_window()
                .or_else(|| self.wm.workspaces[&self.ws_ids[1]].floating.last().copied())
                .map(slot_of),
        ];
        WmKernelState {
            active_ws,
            focused,
            ws_active,
            slots,
        }
    }

    fn apply_raw(&mut self, a: &WmKernelAct) -> Result<(), Refused> {
        let cur = self.project_kernel();
        match *a {
            WmKernelAct::Open(slot) => {
                if self.slot_win[slot as usize].is_some() {
                    return Err(Refused);
                }
                let sid = SurfaceId(self.next_surf);
                self.next_surf += 1;
                let wid = self
                    .wm
                    .open_window(WindowSpec::new(sid, format!("w{slot}"), "term"))
                    .expect("open_window on active output");
                self.slot_win[slot as usize] = Some(wid);
            }
            WmKernelAct::Close(slot) => {
                let Some(wid) = self.slot_win[slot as usize] else {
                    return Err(Refused);
                };
                assert!(self.wm.close_window(wid));
                self.slot_win[slot as usize] = None;
            }
            WmKernelAct::ToggleFloat(slot) => {
                let sl = cur.slots[slot as usize];
                if !sl.present || sl.ws != cur.active_ws || cur.focused != Some(slot) {
                    return Err(Refused);
                }
                if !self.bug_ignore_toggle_float {
                    self.wm.dispatch(WmAction::ToggleFloating);
                }
            }
            WmKernelAct::ToggleFullscreen(slot) => {
                let sl = cur.slots[slot as usize];
                if !sl.present || sl.ws != cur.active_ws || cur.focused != Some(slot) {
                    return Err(Refused);
                }
                self.wm.dispatch(WmAction::ToggleFullscreen);
            }
            WmKernelAct::SwitchWs => {
                let target = self.ws_ids[1 - cur.active_ws as usize];
                assert!(self.wm.switch_workspace(target));
            }
            WmKernelAct::BeginResizeSeam => {
                // Delegate fullscreen/column-count refusal directly to `WmState` so `try_refine_out`
                // catches any dropped guard via `ConformAccepted` (only guard re-entering an already
                // active drag, since `begin_resize_column_seam` is idempotent while the model is not).
                if self.wm.has_active_resize_drag() {
                    return Err(Refused);
                }
                if !self.wm.begin_resize_column_seam(0) {
                    return Err(Refused);
                }
            }
            WmKernelAct::EndResize => {
                if !self.wm.finish_resize_drag() {
                    return Err(Refused);
                }
            }
        }
        // Drain effects and check live invariants on every single step!
        let _ = self.wm.drain_effects();
        Ok(())
    }
}

impl Sut<WmKernelState, WmKernelAct> for RealWmSut {
    fn reset(&mut self) {
        self.wm = WmState::new();
        let (out_id, ws0) = self.wm.add_output("main", (1280.0, 800.0), 1.0);
        // Mark ws0 named and create named ws1 so neither is dynamically pruned when empty.
        if let Some(ws) = self.wm.workspaces.get_mut(&ws0) {
            ws.named = true;
        }
        let ws1 = self.wm.create_workspace(out_id, "ws1").expect("ws1");
        self.ws_ids = [ws0, ws1];
        self.slot_win = [None, None];
        self.next_surf = 1;
        self.history.clear();
        let _ = self.wm.drain_effects();
    }

    fn apply(&mut self, a: &WmKernelAct) -> Result<(), Refused> {
        self.apply_raw(a)?;
        self.history.push(*a);
        Ok(())
    }

    fn observe(&self) -> WmKernelState {
        self.project_kernel()
    }
}

/// Concrete state snapshot for `RealWmSut`: equality/hashing compare actual concrete WM state
/// (kernel state + tiled column ordering + floating stack ordering on both workspaces), while
/// `replay` deterministically reconstructs that exact live `WmState` on `restore`.
#[derive(Clone, Debug)]
struct WmConcreteSnap {
    kernel: WmKernelState,
    tiled_order: [Vec<u8>; 2],
    floating_order: [Vec<u8>; 2],
    replay: Vec<WmKernelAct>,
}

impl PartialEq for WmConcreteSnap {
    fn eq(&self, other: &Self) -> bool {
        self.kernel == other.kernel
            && self.tiled_order == other.tiled_order
            && self.floating_order == other.floating_order
    }
}

impl Eq for WmConcreteSnap {}

impl std::hash::Hash for WmConcreteSnap {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.kernel.hash(state);
        self.tiled_order.hash(state);
        self.floating_order.hash(state);
    }
}

impl Snapshot<WmConcreteSnap> for RealWmSut {
    fn save(&self) -> WmConcreteSnap {
        let slot_of = |wid: WindowId| -> u8 {
            if self.slot_win[0] == Some(wid) {
                0
            } else if self.slot_win[1] == Some(wid) {
                1
            } else {
                panic!("unknown window {wid:?}")
            }
        };
        let tiled_order = [
            self.wm.workspaces[&self.ws_ids[0]]
                .layout
                .windows()
                .into_iter()
                .map(slot_of)
                .collect(),
            self.wm.workspaces[&self.ws_ids[1]]
                .layout
                .windows()
                .into_iter()
                .map(slot_of)
                .collect(),
        ];
        let floating_order = [
            self.wm.workspaces[&self.ws_ids[0]]
                .floating
                .iter()
                .copied()
                .map(slot_of)
                .collect(),
            self.wm.workspaces[&self.ws_ids[1]]
                .floating
                .iter()
                .copied()
                .map(slot_of)
                .collect(),
        ];
        WmConcreteSnap {
            kernel: self.project_kernel(),
            tiled_order,
            floating_order,
            replay: self.history.clone(),
        }
    }

    fn restore(&mut self, snap: WmConcreteSnap) {
        self.reset();
        for a in snap.replay {
            self.apply(&a)
                .expect("deterministic replay of saved WM history");
        }
    }
}

#[test]
fn wm_state_exhaustive_bfs_symmetry_liveness_and_real_sut_refinement() {
    let model = WmKernelModel::default();
    let sp = spec(model);

    // 1. Exhaustive exact BFS safety & deadlock freedom.
    let space = sp.explore(&ExploreOptions {
        name: "wm_kernel_exact".to_owned(),
        ..ExploreOptions::default()
    });
    assert!(
        space.states_len() >= 20,
        "model space unexpectedly tiny: {}",
        space.states_len()
    );

    // 2. Certified symmetry folding (slot 0 <-> slot 1 quotient) proves soundness and reduces states.
    let folded_sp = spec(model).fold();
    let folded_space = folded_sp.explore(&ExploreOptions {
        name: "wm_kernel_folded".to_owned(),
        ..ExploreOptions::default()
    });
    assert!(
        folded_space.states_len() < space.states_len(),
        "expected symmetry folding to reduce state count ({} vs {})",
        folded_space.states_len(),
        space.states_len()
    );

    // 3. Tarjan SCC fairness liveness:
    //    (a) under weak fairness of EndResize, active resize drags always eventually clear;
    //    (b) under strong fairness of SwitchWs + ToggleFullscreen{0,1}, any presented fullscreen
    //        on workspace 0 always eventually stops being presented.
    let resize_props = [Property::AlwaysEventually {
        pred: WmPred::NoActiveResize,
    }];
    let resize_fair = [Fairness::Weak {
        law: WmLaw::EndResize,
    }];
    sp.liveness_of(
        &space,
        &resize_props,
        &resize_fair,
        &LivenessOptions {
            name: "wm_resize_liveness".to_owned(),
        },
    );
    let fs_props = [Property::LeadsTo {
        trigger: WmPred::Ws0FullscreenActive,
        response: WmPred::Ws0FullscreenInactive,
    }];
    let fs_fair = [
        Fairness::Strong {
            law: WmLaw::SwitchWs,
        },
        Fairness::Strong {
            law: WmLaw::ToggleFullscreen0,
        },
        Fairness::Strong {
            law: WmLaw::ToggleFullscreen1,
        },
    ];
    sp.liveness_of(
        &space,
        &fs_props,
        &fs_fair,
        &LivenessOptions {
            name: "wm_fullscreen_exit_liveness".to_owned(),
        },
    );

    // 4. Live `WmState` refinement: replay EVERY edge of the abstract model against real `WmState`,
    //    checking exact state projection AND the full 15-point `check_wm_invariants` oracle!
    let mut real_sut = RealWmSut::new(false);
    let refine_verdict = sp.try_refine_out(
        &space,
        &mut real_sut,
        &RefineOptions {
            name: "wm_real_sut_refinement".to_owned(),
            ..RefineOptions::default()
        },
        |&obs| obs,
        |_expected, _act, sut| check_wm_invariants(&sut.wm).is_ok(),
    );
    refine_verdict.assert_proved();

    // 5. Mermaid stateDiagram-v2 export works cleanly on the quotient graph.
    let mermaid = render_statechart(&model, &folded_space, |s| {
        format!(
            "ws{}_f{:?}_w{}{}",
            s.active_ws,
            s.focused,
            u8::from(s.slots[0].present),
            u8::from(s.slots[1].present)
        )
    });
    assert!(mermaid.starts_with("stateDiagram-v2\n"));

    // 6. Focus-history boundedness check (`Seat::HISTORY_CAP`): cycling focus across more than
    //    HISTORY_CAP distinct windows caps `seat.focus_history` cleanly at HISTORY_CAP.
    let mut cap_wm = WmState::new();
    let _ = cap_wm.add_output("cap", (1280.0, 800.0), 1.0);
    for i in 1..=(Seat::HISTORY_CAP + 8) {
        let _ = cap_wm.open_window(WindowSpec::new(
            SurfaceId(i as u64),
            format!("cap-{i}"),
            "term",
        ));
    }
    assert_eq!(cap_wm.seat.focus_history.len(), Seat::HISTORY_CAP);
    assert!(check_wm_invariants(&cap_wm).is_ok());
}

// ── 2. Full-Verb Deterministic `Tape` + `SwarmMask` + `ReachTracker` Multi-Action Torture ──────

fn verify_snapshot_roundtrip_fidelity(wm: &WmState, rt: &mut ReachTracker, tape: &mut Tape) {
    let json = wm.save_json().expect("save_json");
    let snap: WmSnapshot = serde_json::from_str(&json).expect("valid v1 json");
    let working_areas_match = snap
        .outputs
        .iter()
        .all(|o| o.working_area == wm.working_area(o.id));
    let mut fresh = WmState::new();
    let mut remap = BTreeMap::new();
    let mut fsurf = 10_000u64;
    for o in &snap.outputs {
        let _ = fresh.add_output(&o.name, o.logical_size, o.scale_factor);
    }
    for w in &snap.windows {
        let sid = SurfaceId(fsurf);
        fsurf += 1;
        if let Some(new_id) =
            fresh.open_window(WindowSpec::new(sid, w.title.clone(), w.app_id.clone()))
        {
            remap.insert(w.id, new_id);
        }
    }
    let ok = fresh.restore_snapshot(&snap, &remap);
    let orig_wins: BTreeMap<String, (bool, bool)> = wm
        .windows
        .values()
        .map(|w| (w.title.clone(), (w.flags.floating, w.flags.fullscreen)))
        .collect();
    let fresh_wins: BTreeMap<String, (bool, bool)> = fresh
        .windows
        .values()
        .map(|w| (w.title.clone(), (w.flags.floating, w.flags.fullscreen)))
        .collect();
    let orig_focus_title = wm.focused_window().map(|id| wm.windows[&id].title.as_str());
    let fresh_focus_title = fresh
        .focused_window()
        .map(|id| fresh.windows[&id].title.as_str());
    let mut orig_named: Vec<(String, BTreeMap<String, String>)> = wm
        .workspaces
        .values()
        .filter(|ws| ws.named)
        .map(|ws| (ws.name.clone(), ws.tags.clone()))
        .collect();
    let mut fresh_named: Vec<(String, BTreeMap<String, String>)> = fresh
        .workspaces
        .values()
        .filter(|ws| ws.named)
        .map(|ws| (ws.name.clone(), ws.tags.clone()))
        .collect();
    orig_named.sort();
    fresh_named.sort();

    // `restore_focus` restores `snap.focused_window` whenever `Some`, and falls back to the
    // primary output's active workspace when `snap.focused_window` is `None` (since v1
    // `WmSnapshot` does not serialize `active_output`).
    let focus_matches = match orig_focus_title {
        Some(t) => fresh_focus_title == Some(t),
        None => wm.outputs.len() > 1 || fresh_focus_title.is_none(),
    };

    let fidelity_ok = ok
        && working_areas_match
        && fresh.projection == snap.projection
        && orig_wins == fresh_wins
        && focus_matches
        && orig_named == fresh_named
        && check_wm_invariants(&fresh).is_ok();
    if !fidelity_ok {
        tape.show(
            "snapshot_fidelity_mismatch",
            format!(
                "wa={working_areas_match} wins={} focus={orig_focus_title:?}/{fresh_focus_title:?} named={}",
                orig_wins == fresh_wins,
                orig_named == fresh_named
            ),
        );
    }
    rt.always("snapshot_roundtrip_fidelity", fidelity_ok);
    rt.sometimes("reached_snapshot_restore", ok);
    rt.sometimes(
        "snapshot_restored_floating",
        ok && orig_wins.values().any(|&(fl, _)| fl),
    );
    rt.sometimes(
        "snapshot_restored_fullscreen",
        ok && orig_wins.values().any(|&(_, fs)| fs),
    );
}

#[test]
fn wm_state_full_verb_pbt_reachability_and_swarm_torture() {
    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "wm_invariants_hold");
    tmpl.expect(ReachKind::Always, "configure_serials_monotonic");
    tmpl.expect(ReachKind::Always, "floating_origin_clamped");
    tmpl.expect(ReachKind::Always, "snapshot_roundtrip_fidelity");
    tmpl.expect(ReachKind::Sometimes, "reached_floating");
    tmpl.expect(ReachKind::Sometimes, "reached_fullscreen");
    tmpl.expect(ReachKind::Sometimes, "reached_tabbed");
    tmpl.expect(ReachKind::Sometimes, "reached_multi_pane_column");
    tmpl.expect(ReachKind::Sometimes, "reached_resize_drag");
    tmpl.expect(ReachKind::Sometimes, "reached_multi_workspace");
    tmpl.expect(ReachKind::Sometimes, "reached_overview");
    tmpl.expect(ReachKind::Sometimes, "reached_layer_exclusive_zone");
    tmpl.expect(ReachKind::Sometimes, "removed_output_with_windows");
    tmpl.expect(ReachKind::Sometimes, "reached_snapshot_restore");
    tmpl.expect(ReachKind::Sometimes, "snapshot_restored_floating");
    tmpl.expect(ReachKind::Sometimes, "snapshot_restored_fullscreen");

    let sim = simulate(
        &TrialOptions {
            name: "wm_full_verb_torture".to_owned(),
            seed: 0x2026_020c,
            trials: 96,
            shrink_replays: 256,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            // Balanced `swarm_mask` over 10 action families (always keep open/close family 0 active
            // so windows exist; `swarm_mask` avoids `fresh_biased` starving high-index families).
            let raw_mask = swarm_mask(tape, 10);
            let mask = SwarmMask::from_bits(raw_mask.bits() | 1, 10);

            let mut wm = WmState::new();
            let (out0, _ws0) = wm.add_output("dp-1", (1440.0, 900.0), 2.0);
            let mut next_surf = 1u64;
            let mut last_serial = 0u64;
            let mut layer_ids = Vec::new();
            let _ = wm.drain_effects();

            let steps = tape.uint_span(16, 40) as usize;
            for step in 0..steps {
                if tape.draw_limit_hit() {
                    break;
                }
                let family = tape.pick(10) as u8;
                let family = if mask.enabled(family) { family } else { 0 };
                let win_ids: Vec<WindowId> = wm.windows.keys().copied().collect();
                let ws_ids: Vec<WorkspaceId> = wm.workspaces.keys().copied().collect();
                let out_ids: Vec<OutputId> = wm.outputs.keys().copied().collect();

                match family {
                    0 => {
                        // Open (standard or split, across primary OR secondary output when present)
                        // or close windows.
                        let op = tape.pick(4);
                        if win_ids.len() < 8 && (op < 3 || win_ids.is_empty()) {
                            let sid = SurfaceId(next_surf);
                            next_surf += 1;
                            let mut spec_w = WindowSpec::new(sid, format!("t{next_surf}"), "term");
                            if out_ids.len() >= 2 && tape.bool() {
                                if let Some(sec_out) = out_ids.iter().copied().find(|&o| o != out0)
                                {
                                    if let Some(sec_ws) =
                                        wm.outputs.get(&sec_out).map(|o| o.active_workspace)
                                    {
                                        spec_w.workspace = Some(sec_ws);
                                    }
                                }
                            }
                            if tape.bool() {
                                spec_w.constraints = SizeConstraints {
                                    min_width: 140.0,
                                    min_height: 90.0,
                                    max_width: None,
                                    max_height: None,
                                    step_x: Some(8.0),
                                    step_y: Some(16.0),
                                    aspect_ratio: None,
                                };
                            }
                            let split = match op {
                                0 => SplitPlacement::Default,
                                1 => SplitPlacement::Vertical,
                                _ => SplitPlacement::Horizontal,
                            };
                            let _ = wm.open_window_split(spec_w, split);
                        } else if !win_ids.is_empty() {
                            let idx = tape.pick(win_ids.len() as u64) as usize;
                            let _ = wm.close_window(win_ids[idx]);
                        }
                    }
                    1 => {
                        // Directional focus & window focus.
                        match tape.pick(6) {
                            0 => wm.dispatch(WmAction::FocusDir(Direction::Left)),
                            1 => wm.dispatch(WmAction::FocusDir(Direction::Right)),
                            2 => wm.dispatch(WmAction::FocusDir(Direction::Up)),
                            3 => wm.dispatch(WmAction::FocusDir(Direction::Down)),
                            4 => wm.dispatch(WmAction::FocusFirst),
                            _ => wm.dispatch(WmAction::FocusLast),
                        }
                    }
                    2 => {
                        // Structural strip moves: MoveDir, ConsumeOrExpel, PivotWindow.
                        match tape.pick(8) {
                            0 => wm.dispatch(WmAction::MoveDir(Direction::Left)),
                            1 => wm.dispatch(WmAction::MoveDir(Direction::Right)),
                            2 => wm.dispatch(WmAction::MoveDir(Direction::Up)),
                            3 => wm.dispatch(WmAction::MoveDir(Direction::Down)),
                            4 => wm.dispatch(WmAction::ConsumeOrExpel(Side::Left)),
                            5 => wm.dispatch(WmAction::ConsumeOrExpel(Side::Right)),
                            6 => wm.dispatch(WmAction::PivotWindow { dir: Side::Left }),
                            _ => wm.dispatch(WmAction::PivotWindow { dir: Side::Right }),
                        }
                    }
                    3 => {
                        // Split seam drags, coupled keyboard resize, equalize, begin/end drag.
                        match tape.pick(7) {
                            0 => wm.dispatch(WmAction::BeginResizeColumnSeam { left_col: 0 }),
                            1 => wm.dispatch(WmAction::BeginResizeStackSeam { col: 0, top_idx: 0 }),
                            2 => {
                                let delta = (tape.int_span(-120, 120)) as f32;
                                wm.dispatch(WmAction::ResizeColumnSeam {
                                    left_col: 0,
                                    delta_px: delta,
                                });
                            }
                            3 => {
                                let delta = (tape.int_span(-120, 120)) as f32;
                                wm.dispatch(WmAction::ResizeStackSeam {
                                    col: 0,
                                    top_idx: 0,
                                    delta_px: delta,
                                });
                            }
                            4 => {
                                let dx = (tape.int_span(-80, 80)) as f32;
                                let dy = (tape.int_span(-80, 80)) as f32;
                                wm.dispatch(WmAction::ResizeFocusedCoupled {
                                    dx_px: dx,
                                    dy_px: dy,
                                });
                            }
                            5 => wm.dispatch(WmAction::EqualizeSplits),
                            _ => wm.dispatch(WmAction::EndResizeDrag),
                        }
                    }
                    4 => {
                        // Presets, full-width, tabbed, fullscreen.
                        match tape.pick(5) {
                            0 => wm.dispatch(WmAction::CycleWidthPreset {
                                forward: tape.bool(),
                            }),
                            1 => wm.dispatch(WmAction::CycleHeightPreset {
                                forward: tape.bool(),
                            }),
                            2 => wm.dispatch(WmAction::ToggleFullWidth),
                            3 => wm.dispatch(WmAction::ToggleTabbed),
                            _ => wm.dispatch(WmAction::ToggleFullscreen),
                        }
                    }
                    5 => {
                        // Floating lifecycle: toggle, move, resize, raise, begin floating drag.
                        match tape.pick(5) {
                            0 => {
                                wm.dispatch(WmAction::ToggleFloating);
                                if tape.bool() {
                                    if let Some(fw) =
                                        wm.focused_window().filter(|&w| wm.is_floating_window(w))
                                    {
                                        wm.dispatch(WmAction::MoveFloating {
                                            window: fw,
                                            x: tape.int_span(-1200, 2600) as f32,
                                            y: tape.int_span(-800, 1800) as f32,
                                        });
                                        if let (Some(r), Some(&ws_id)) =
                                            (wm.floating_rect(fw), wm.window_workspace.get(&fw))
                                        {
                                            let oid = wm.workspaces[&ws_id].output;
                                            let wa = wm.working_area(oid);
                                            let min_vis_x =
                                                FLOAT_MIN_VISIBLE_PX.min(r.width).min(wa.width);
                                            let min_vis_y =
                                                FLOAT_MIN_VISIBLE_PX.min(r.height).min(wa.height);
                                            let min_x = wa.x + min_vis_x - r.width;
                                            let max_x = (wa.right() - min_vis_x).max(min_x);
                                            let min_y = wa.y;
                                            let max_y = (wa.bottom() - min_vis_y).max(min_y);
                                            let clamped = r.x >= min_x - 0.5
                                                && r.x <= max_x + 0.5
                                                && r.y >= min_y - 0.5
                                                && r.y <= max_y + 0.5;
                                            rt.always("floating_origin_clamped", clamped);
                                        }
                                    }
                                }
                            }
                            1 if !win_ids.is_empty() => {
                                let float_wins: Vec<WindowId> = win_ids
                                    .iter()
                                    .copied()
                                    .filter(|&w| wm.is_floating_window(w))
                                    .collect();
                                let pool = if float_wins.is_empty() {
                                    &win_ids
                                } else {
                                    &float_wins
                                };
                                let w = pool[tape.pick(pool.len() as u64) as usize];
                                wm.dispatch(WmAction::MoveFloating {
                                    window: w,
                                    x: tape.int_span(-1200, 2600) as f32,
                                    y: tape.int_span(-800, 1800) as f32,
                                });
                                if let (Some(r), Some(&ws_id)) =
                                    (wm.floating_rect(w), wm.window_workspace.get(&w))
                                {
                                    let oid = wm.workspaces[&ws_id].output;
                                    let wa = wm.working_area(oid);
                                    let min_vis_x = FLOAT_MIN_VISIBLE_PX.min(r.width).min(wa.width);
                                    let min_vis_y =
                                        FLOAT_MIN_VISIBLE_PX.min(r.height).min(wa.height);
                                    let min_x = wa.x + min_vis_x - r.width;
                                    let max_x = (wa.right() - min_vis_x).max(min_x);
                                    let min_y = wa.y;
                                    let max_y = (wa.bottom() - min_vis_y).max(min_y);
                                    let clamped = r.x >= min_x - 0.5
                                        && r.x <= max_x + 0.5
                                        && r.y >= min_y - 0.5
                                        && r.y <= max_y + 0.5;
                                    rt.always("floating_origin_clamped", clamped);
                                }
                            }
                            2 if !win_ids.is_empty() => {
                                let w = win_ids[tape.pick(win_ids.len() as u64) as usize];
                                wm.dispatch(WmAction::ResizeFloating {
                                    window: w,
                                    x: tape.int_span(-400, 1800) as f32,
                                    y: tape.int_span(-400, 1200) as f32,
                                    width: tape.uint_span(40, 1200) as f32,
                                    height: tape.uint_span(40, 800) as f32,
                                });
                            }
                            3 if !win_ids.is_empty() => {
                                let w = win_ids[tape.pick(win_ids.len() as u64) as usize];
                                wm.dispatch(WmAction::RaiseFloating(w));
                            }
                            _ if !win_ids.is_empty() => {
                                let w = win_ids[tape.pick(win_ids.len() as u64) as usize];
                                wm.dispatch(WmAction::BeginResizeFloating(w));
                            }
                            _ => {}
                        }
                    }
                    6 => {
                        // Workspaces, tags, overview, projection, DropWindow.
                        match tape.pick(7) {
                            0 if ws_ids.len() < 6 => {
                                let oid = out_ids[tape.pick(out_ids.len() as u64) as usize];
                                wm.dispatch(WmAction::CreateWorkspace {
                                    output: oid,
                                    name: format!("ws_{step}"),
                                });
                            }
                            1 if !ws_ids.is_empty() => {
                                let ws = ws_ids[tape.pick(ws_ids.len() as u64) as usize];
                                wm.dispatch(WmAction::SwitchWorkspace(ws));
                            }
                            2 if !ws_ids.is_empty() => {
                                let ws = ws_ids[tape.pick(ws_ids.len() as u64) as usize];
                                wm.dispatch(WmAction::SetWorkspaceTag {
                                    workspace: ws,
                                    key: "role".to_owned(),
                                    value: format!("r{step}"),
                                });
                            }
                            3 => wm.dispatch(WmAction::ToggleOverview),
                            4 => wm.dispatch(WmAction::ToggleFitAllOverview),
                            5 => wm.dispatch(WmAction::ToggleProjection),
                            _ if !win_ids.is_empty() && !ws_ids.is_empty() => {
                                let w = win_ids[tape.pick(win_ids.len() as u64) as usize];
                                let ws = ws_ids[tape.pick(ws_ids.len() as u64) as usize];
                                wm.dispatch(WmAction::DropWindow {
                                    window: w,
                                    workspace: ws,
                                    local_x: tape.uint_span(0, 1400) as f32,
                                    local_y: tape.uint_span(0, 850) as f32,
                                });
                            }
                            _ => {}
                        }
                    }
                    7 => {
                        // Layer surfaces (exclusive zones) & output resize/multi-output add/remove.
                        match tape.pick(4) {
                            0 if layer_ids.len() < 3 => {
                                let sid = SurfaceId(next_surf);
                                next_surf += 1;
                                let anchor = match tape.pick(3) {
                                    0 => LayerAnchor::TOP_BAR,
                                    1 => LayerAnchor::LEFT_RAIL,
                                    _ => LayerAnchor {
                                        top: false,
                                        bottom: true,
                                        left: true,
                                        right: true,
                                    },
                                };
                                if let Some(lid) = wm.add_layer_surface(
                                    out0,
                                    sid,
                                    LayerZ::Top,
                                    anchor,
                                    (0.0, 32.0),
                                    [0.0; 4],
                                    32.0,
                                    KeyboardInteractivity::None,
                                ) {
                                    layer_ids.push(lid);
                                }
                            }
                            1 if !layer_ids.is_empty() => {
                                let idx = tape.pick(layer_ids.len() as u64) as usize;
                                let lid = layer_ids.swap_remove(idx);
                                let _ = wm.remove_layer_surface(lid);
                            }
                            2 => {
                                let w = tape.uint_span(800, 2560) as f32;
                                let h = tape.uint_span(600, 1440) as f32;
                                wm.dispatch(WmAction::ResizeOutput {
                                    output: out0,
                                    logical_size: (w, h),
                                    scale_factor: 1.0,
                                });
                            }
                            _ => {
                                if out_ids.len() < 2 {
                                    let (_sec, sec_ws) =
                                        wm.add_output("dp-2", (1280.0, 720.0), 1.0);
                                    if win_ids.len() < 7 && tape.bool() {
                                        // Seed a window directly on the new output so removal tests
                                        // live multi-output window & drag migration.
                                        let sid = SurfaceId(next_surf);
                                        next_surf += 1;
                                        let mut sp_w =
                                            WindowSpec::new(sid, format!("sec{next_surf}"), "term");
                                        sp_w.workspace = Some(sec_ws);
                                        let _ = wm.open_window(sp_w);
                                    }
                                } else {
                                    // Remove the secondary output so out0 stays anchored.
                                    let secondary = out_ids.iter().copied().find(|&o| o != out0);
                                    if let Some(sec) = secondary {
                                        let sec_wins: Vec<WindowId> = wm
                                            .window_workspace
                                            .iter()
                                            .filter(|(_, &ws_id)| {
                                                wm.workspaces
                                                    .get(&ws_id)
                                                    .is_some_and(|ws| ws.output == sec)
                                            })
                                            .map(|(&w, _)| w)
                                            .collect();
                                        let had_wins = !sec_wins.is_empty();
                                        if let Some(&w) =
                                            sec_wins.iter().find(|&&w| wm.is_floating_window(w))
                                        {
                                            let _ = wm.begin_resize_floating(w);
                                        }
                                        let _ = wm.remove_output(sec);
                                        rt.sometimes("removed_output_with_windows", had_wins);
                                    }
                                }
                            }
                        }
                    }
                    8 => {
                        // Tick view easing / snap views / gutter hit tests.
                        let _ = wm.tick(0.016);
                        if tape.bool() {
                            let _ = wm.snap_views();
                        }
                        let gutters = wm.split_gutters(out0);
                        if let Some(g) = gutters.first() {
                            let mid = Vec2::new(
                                g.rect.x + g.rect.width * 0.5,
                                g.rect.y + g.rect.height * 0.5,
                            );
                            let _ = wm.hit_test_split_gutter(out0, mid);
                        }
                    }
                    _ => {
                        // v1 JSON snapshot round-trip fidelity into a fresh live WmState!
                        verify_snapshot_roundtrip_fidelity(&wm, rt, tape);
                    }
                }

                // Check configure-serial strict monotonicity on every drained effect batch.
                let mut serial_ok = true;
                for fx in wm.drain_effects() {
                    if let WmEffect::ConfigureWindow { configure, .. } = fx {
                        if configure.serial.0 <= last_serial {
                            serial_ok = false;
                        }
                        last_serial = configure.serial.0;
                    }
                }
                rt.always("configure_serials_monotonic", serial_ok);

                // Check full 15-point live WM invariant oracle!
                let inv_res = check_wm_invariants(&wm);
                if let Err(ref why) = inv_res {
                    tape.show("invariant_error", why);
                }
                rt.always("wm_invariants_hold", inv_res.is_ok());

                // Record reachability coverage milestones & watermarks.
                rt.maximize("peak_windows", wm.windows.len() as i64);
                rt.maximize("peak_workspaces", wm.workspaces.len() as i64);
                rt.sometimes(
                    "reached_floating",
                    wm.windows.values().any(|w| w.flags.floating),
                );
                rt.sometimes(
                    "reached_fullscreen",
                    wm.windows.values().any(|w| w.flags.fullscreen),
                );
                rt.sometimes("reached_resize_drag", wm.has_active_resize_drag());
                rt.sometimes("reached_multi_workspace", wm.workspaces.len() >= 2);
                rt.sometimes("reached_overview", wm.outputs.values().any(|o| o.overview));
                rt.sometimes(
                    "reached_layer_exclusive_zone",
                    wm.working_area(out0).height < wm.outputs[&out0].logical_size.1 - 1.0
                        || wm.working_area(out0).width < wm.outputs[&out0].logical_size.0 - 1.0,
                );
                // Detect tabbed / multi-pane columns via saved StripLayout JSON state.
                for ws in wm.workspaces.values() {
                    if let Some(val) = ws.layout.save_state() {
                        if let Some(cols) = val.get("columns").and_then(|c| c.as_array()) {
                            let has_tabbed = cols.iter().any(|c| {
                                c.get("display").and_then(|d| d.as_str()) == Some("Tabbed")
                            });
                            let has_stack = cols.iter().any(|c| {
                                c.get("panes")
                                    .and_then(|p| p.as_array())
                                    .is_some_and(|p| p.len() >= 2)
                            });
                            rt.sometimes("reached_tabbed", has_tabbed);
                            rt.sometimes("reached_multi_pane_column", has_stack);
                        }
                    }
                }
            }
            // Also verify end-of-trial snapshot round-trip fidelity so floating/fullscreen/tag
            // states reached during any SwarmMask trial are always round-trip checked.
            verify_snapshot_roundtrip_fidelity(&wm, rt, tape);
        },
    );
    // Verify `remove_output` cleanly clears an active tiled seam resize drag hosted on the
    // removed output and migrates its windows to the surviving output without stale flags.
    let mut drag_out_wm = WmState::new();
    let (primary_o, _) = drag_out_wm.add_output("dp-1", (1280.0, 800.0), 1.0);
    let (sec_o, sec_ws) = drag_out_wm.add_output("dp-2", (1280.0, 800.0), 1.0);
    assert!(drag_out_wm.switch_workspace(sec_ws));
    let _ = drag_out_wm.open_window(WindowSpec::new(SurfaceId(1), "s1", "term"));
    let _ = drag_out_wm.open_window(WindowSpec::new(SurfaceId(2), "s2", "term"));
    assert!(drag_out_wm.begin_resize_column_seam(0));
    assert!(drag_out_wm.has_active_resize_drag());
    assert!(drag_out_wm.remove_output(sec_o));
    assert!(!drag_out_wm.has_active_resize_drag());
    assert_eq!(drag_out_wm.outputs.len(), 1);
    assert_eq!(drag_out_wm.active_output(), Some(primary_o));
    assert_eq!(drag_out_wm.windows.len(), 2);
    assert!(check_wm_invariants(&drag_out_wm).is_ok());

    sim.verdict.assert_ok();
    assert!(sim.reach.watermark("peak_windows").unwrap().best >= 3);
    assert!(sim.reach.watermark("peak_workspaces").unwrap().best >= 2);
}

// ── 3. Pure `StripLayout` ShortLex PBT: Geometry Conservation & Split-Revert Invariants ────────

#[test]
fn strip_layout_shortlex_pbt_geometry_conservation_and_split_revert() {
    let input = LayoutInput {
        working_area: Rect2D::new(0.0, 0.0, 1280.0, 800.0),
        gap: 8.0,
        pad: 8.0,
        ..LayoutInput::default()
    };

    let verdict = check(
        &TrialOptions {
            name: "strip_layout_pbt".to_owned(),
            seed: 0x5719_1a07,
            trials: 120,
            shrink_replays: 256,
            ..TrialOptions::default()
        },
        |tape| {
            let mut strip = StripLayout::new();
            let mut live = BTreeSet::new();
            let mut next_id = 1u64;
            let steps = tape.uint_span(8, 30) as usize;

            for _ in 0..steps {
                if tape.draw_limit_hit() {
                    break;
                }
                match tape.pick(12) {
                    0 if live.len() < 8 => {
                        let id = WindowId(next_id);
                        next_id += 1;
                        strip.add_column(id, ColumnWidth::Proportion(0.5), None, true);
                        live.insert(id);
                    }
                    1 if live.len() < 8 && !strip.columns.is_empty() => {
                        let id = WindowId(next_id);
                        next_id += 1;
                        let col = tape.pick(strip.columns.len() as u64) as usize;
                        strip.add_pane(col, None, id, true);
                        live.insert(id);
                    }
                    2 if live.len() < 8 => {
                        let id = WindowId(next_id);
                        next_id += 1;
                        let near = strip.active_pane();
                        let split = if tape.bool() {
                            SplitPlacement::Vertical
                        } else {
                            SplitPlacement::Horizontal
                        };
                        strip.insert_split_window(id, near, split, input, 0.0, true);
                        live.insert(id);
                    }
                    3 if !live.is_empty() => {
                        let ids: Vec<WindowId> = live.iter().copied().collect();
                        let victim = ids[tape.pick(ids.len() as u64) as usize];
                        if !strip.remove(victim) {
                            return false;
                        }
                        live.remove(&victim);
                    }
                    4 => {
                        let side = if tape.bool() { Side::Left } else { Side::Right };
                        let _ = strip.consume_or_expel(side);
                    }
                    5 => {
                        let side = if tape.bool() { Side::Left } else { Side::Right };
                        let _ = strip.pivot_window(side, input);
                    }
                    6 => {
                        let side = if tape.bool() { Side::Left } else { Side::Right };
                        let _ = strip.move_column(side);
                    }
                    7 => {
                        let _ = strip.move_pane(tape.bool());
                    }
                    8 if strip.columns.len() >= 2 => {
                        // Coupled column-seam drag MUST conserve `w[c] + w[c+1]` and honor MIN_SPLIT_COL_PX!
                        // Note: `column_spans` returns `(left_edge, width)` per column.
                        let left_col = tape.pick((strip.columns.len() - 1) as u64) as usize;
                        let delta = tape.int_span(-160, 160) as f32;
                        let before =
                            strip.column_spans(input.working_area.width, input.gap, input.pad);
                        let pair_before = before[left_col].1 + before[left_col + 1].1;
                        if strip.resize_column_seam(left_col, delta, input) {
                            let after =
                                strip.column_spans(input.working_area.width, input.gap, input.pad);
                            let w_l = after[left_col].1;
                            let w_r = after[left_col + 1].1;
                            if (w_l + w_r - pair_before).abs() > 1.0 {
                                tape.show("seam_width_drift", (w_l + w_r) - pair_before);
                                return false;
                            }
                            if w_l + 1.0 < MIN_SPLIT_COL_PX.min(pair_before * 0.5)
                                || w_r + 1.0 < MIN_SPLIT_COL_PX.min(pair_before * 0.5)
                            {
                                tape.show("seam_below_min", format!("w_l={w_l}, w_r={w_r}"));
                                return false;
                            }
                        }
                    }
                    9 if !strip.columns.is_empty() => {
                        // Coupled stack-seam drag MUST conserve `h[top] + h[top + 1]` and honor
                        // `MIN_STACK_ROW_PX` (matching the column-seam conservation check!).
                        let col = tape.pick(strip.columns.len() as u64) as usize;
                        if strip.columns[col].panes.len() >= 2
                            && strip.columns[col].display == Display::Normal
                        {
                            let top =
                                tape.pick((strip.columns[col].panes.len() - 1) as u64) as usize;
                            let top_id = strip.columns[col].panes[top].id;
                            let bot_id = strip.columns[col].panes[top + 1].id;
                            let view = (input.working_area.width, input.working_area.height);
                            let before = strip.place(view, input.gap, input.pad);
                            let h_top_before = before
                                .iter()
                                .find(|p| p.id == top_id)
                                .expect("top pane placed")
                                .rect
                                .height;
                            let h_bot_before = before
                                .iter()
                                .find(|p| p.id == bot_id)
                                .expect("bot pane placed")
                                .rect
                                .height;
                            let pair_h_before = h_top_before + h_bot_before;
                            let delta = tape.int_span(-160, 160) as f32;
                            if strip.resize_stack_seam(col, top, delta, input) {
                                let after = strip.place(view, input.gap, input.pad);
                                let h_top_after = after
                                    .iter()
                                    .find(|p| p.id == top_id)
                                    .expect("top pane placed after")
                                    .rect
                                    .height;
                                let h_bot_after = after
                                    .iter()
                                    .find(|p| p.id == bot_id)
                                    .expect("bot pane placed after")
                                    .rect
                                    .height;
                                if (h_top_after + h_bot_after - pair_h_before).abs() > 1.0 {
                                    tape.show(
                                        "stack_seam_height_drift",
                                        (h_top_after + h_bot_after) - pair_h_before,
                                    );
                                    return false;
                                }
                                let min_h = MIN_STACK_ROW_PX.min(pair_h_before * 0.5);
                                if h_top_after + 1.0 < min_h || h_bot_after + 1.0 < min_h {
                                    tape.show(
                                        "stack_seam_below_min",
                                        format!(
                                            "top={h_top_after}, bot={h_bot_after}, min={min_h}"
                                        ),
                                    );
                                    return false;
                                }
                            }
                        }
                    }
                    10 => {
                        let _ = strip.equalize_splits(input);
                    }
                    _ => {
                        let _ = strip.cycle_width(
                            tape.bool(),
                            input.working_area.width,
                            input.gap,
                            input.pad,
                        );
                        let _ = strip.cycle_height(
                            tape.bool(),
                            input.working_area.height,
                            input.gap,
                            input.pad,
                        );
                        if tape.bool() {
                            strip.toggle_tabbed();
                        }
                        if tape.bool() {
                            strip.toggle_full_width();
                        }
                    }
                }

                if let Err(why) = check_strip_layout_invariants(&strip, input, &live) {
                    tape.show("strip_invariant_error", why);
                    return false;
                }
            }
            true
        },
    );
    verdict.assert_ok();

    // Verify `Mod+D` vertical-split revert: opening a split-born peer narrows a full-width
    // single column into a 50/50 split, and closing the split-born peer restores full width.
    let mut split_strip = StripLayout::new();
    let w1 = WindowId(1);
    let w2 = WindowId(2);
    split_strip.add_column(w1, ColumnWidth::Proportion(1.0), None, true);
    let orig_width = split_strip.column_spans(input.working_area.width, input.gap, input.pad)[0].1;
    split_strip.insert_split_window(w2, Some(w1), SplitPlacement::Vertical, input, 0.0, true);
    assert_eq!(split_strip.columns.len(), 2);
    let split_spans = split_strip.column_spans(input.working_area.width, input.gap, input.pad);
    assert!(split_spans[0].1 < orig_width - 100.0);
    assert!((split_spans[0].1 - split_spans[1].1).abs() < 1.0);
    assert!(split_strip.remove(w2));
    assert_eq!(split_strip.columns.len(), 1);
    let restored_width =
        split_strip.column_spans(input.working_area.width, input.gap, input.pad)[0].1;
    assert!(
        (restored_width - orig_width).abs() < 1.0,
        "split-revert width drift: orig={orig_width}, restored={restored_width}"
    );
}

// ── 3b. Adversarial / Damaged `WmSnapshot` Restore Robustness PBT ──────────────────────────────

#[test]
fn wm_restore_snapshot_damaged_input_pbt() {
    let verdict = check(
        &TrialOptions {
            name: "wm_damaged_snapshot_restore".to_owned(),
            seed: 0xbad5_aa90,
            trials: 120,
            shrink_replays: 256,
            ..TrialOptions::default()
        },
        |tape| {
            let mut src = WmState::new();
            let (out0, _) = src.add_output("dp-1", (1280.0, 800.0), 1.0);
            if tape.bool() {
                let _ = src.create_workspace(out0, "code");
            }
            let n_src = tape.uint_span(1, 5) as usize;
            for i in 1..=n_src {
                let _ = src.open_window(WindowSpec::new(
                    SurfaceId(i as u64),
                    format!("s{i}"),
                    "term",
                ));
            }
            if tape.bool() {
                src.dispatch(WmAction::ToggleFloating);
            }
            if tape.bool() {
                src.dispatch(WmAction::ToggleFullscreen);
            }
            let mut snap = src.snapshot();

            // Inject adversarial corruptions into `snap`:
            if tape.bool() {
                // Corrupt `layout_state` with wrong JSON shape.
                for ws in &mut snap.workspaces {
                    ws.layout_state = Some(serde_json::json!({"columns": "corrupt_not_array"}));
                }
            }
            if tape.bool() && !snap.workspaces.is_empty() && !snap.windows.is_empty() {
                // Duplicate a window ID into both `windows` and `floating` and as `fullscreen_window`.
                let dup_id = snap.windows[0].id;
                snap.workspaces[0].windows.push(dup_id);
                snap.workspaces[0].floating.push(dup_id);
                snap.workspaces[0].fullscreen_window = Some(dup_id);
            }
            if tape.bool() {
                // Non-finite / negative view_offset and local_rect coordinates.
                for ws in &mut snap.workspaces {
                    ws.view_offset = if tape.bool() { f32::NAN } else { -5000.0 };
                }
                for w in &mut snap.windows {
                    w.local_rect = Rect2D::new(f32::INFINITY, f32::NAN, -10.0, 0.0);
                }
            }
            if tape.bool() {
                // Conflicting duplicate grid coords + dangling output references + phantom fullscreen.
                for ws in &mut snap.workspaces {
                    ws.grid_row = Some(0);
                    ws.grid_col = Some(0);
                    if tape.bool() {
                        ws.fullscreen_window = Some(WindowId(999_999));
                    }
                }
            }
            if tape.bool() {
                // Dangling focus pointing to a non-existent saved window.
                snap.focused_window = Some(WindowId(888_888));
            }

            // Build a live target `WmState` with an active resize drag and a different window count!
            let mut target = WmState::new();
            let _ = target.add_output("dp-1", (1440.0, 900.0), 2.0);
            if tape.bool() {
                let _ = target.add_output("dp-2", (1024.0, 768.0), 1.0);
            }
            let n_live = tape.uint_span(1, 6) as usize;
            let mut live_ids = Vec::with_capacity(n_live);
            for i in 1..=n_live {
                if let Some(id) = target.open_window(WindowSpec::new(
                    SurfaceId(100 + i as u64),
                    format!("live{i}"),
                    "term",
                )) {
                    live_ids.push(id);
                }
            }
            if live_ids.len() >= 2 && tape.bool() {
                let _ = target.begin_resize_column_seam(0);
            }

            // Partial / subset / empty remap from saved IDs to live IDs.
            let mut remap = BTreeMap::new();
            for (idx, w) in snap.windows.iter().enumerate() {
                if idx < live_ids.len() && tape.bool() {
                    remap.insert(w.id, live_ids[idx]);
                }
            }

            let restored = target.restore_snapshot(&snap, &remap);
            if !restored {
                return false;
            }
            // Every live window must survive on exact 1 workspace, and ALL invariants must hold!
            if target.windows.len() != live_ids.len() || target.has_active_resize_drag() {
                return false;
            }
            if let Err(why) = check_wm_invariants(&target) {
                tape.show("damaged_restore_error", why);
                return false;
            }
            true
        },
    );
    verdict.assert_ok();
}

// ── 4. `SimFs` 512 B Crash-Tear Durability Proof for `WmSnapshot` via `glyph-verify/sim` ──────

fn make_sample_wm_json(n_windows: usize, perspective: bool) -> (WmState, String) {
    let mut wm = WmState::new();
    let _ = wm.add_output("main", (1440.0, 900.0), 2.0);
    if perspective {
        wm.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    }
    for i in 1..=n_windows {
        let _ = wm.open_window(WindowSpec::new(
            SurfaceId(i as u64),
            format!("pane-{i}"),
            "term",
        ));
    }
    if n_windows >= 2 {
        wm.dispatch(WmAction::ToggleFloating);
    }
    let json = wm.save_json().expect("save_json");
    (wm, json)
}

#[test]
fn wm_snapshot_simfs_512b_crash_consistency_and_shortlex_shrink() {
    let (_wm1, json1) = make_sample_wm_json(2, false);
    let (_wm2, json2) = make_sample_wm_json(5, true);
    // Ensure both snapshots exceed one 512 B disk sector so intra-sector & cross-sector tears occur!
    assert!(
        json1.len() > 512 && json2.len() > 1024,
        "snapshots must span multiple 512 B sectors (got {} and {} bytes)",
        json1.len(),
        json2.len()
    );
    let snap1: WmSnapshot = serde_json::from_str(&json1).unwrap();
    let snap2: WmSnapshot = serde_json::from_str(&json2).unwrap();

    // 1. Exhaustive deterministic `run_cut_sweep` over atomic `write_atomic` persistence:
    //    EVERY mutating-edge crash cut across multiple crash seeds leaves either snap1 or snap2
    //    intact and valid!
    let sweep = run_cut_sweep(
        SimFsFaults::clean(),
        &[1, 7, 42, 99],
        |fs| {
            fs.create_dir_all("/wm")?;
            fs.write_atomic("/wm/state.json", json1.as_bytes())?;
            fs.write_atomic("/wm/state.json", json2.as_bytes())?;
            Ok(())
        },
        |fs| {
            if !fs.exists("/wm/state.json").unwrap_or(false) {
                return Ok(());
            }
            let bytes = fs
                .read("/wm/state.json")
                .map_err(|e| format!("read: {e}"))?;
            let parsed: WmSnapshot = serde_json::from_slice(&bytes)
                .map_err(|e| format!("corrupt JSON after atomic crash cut: {e}"))?;
            if parsed != snap1 && parsed != snap2 {
                return Err("snapshot matched neither committed generation".to_owned());
            }
            Ok(())
        },
    );
    assert!(
        sweep.passed && sweep.baseline_ok,
        "atomic WmSnapshot cut sweep failed: {sweep:?}"
    );
    assert!(sweep.checks >= 16);

    // 2. Tape-driven `SimFs::crash_from(tape)` via `glyph-verify/sim` `ChoiceSource`:
    //    Atomic `write_atomic` survives 100% of random 512 B crash tears.
    let atomic_proof = check(
        &TrialOptions {
            name: "wm_snapshot_atomic_crash_safe".to_owned(),
            seed: 99,
            trials: 64,
            ..TrialOptions::default()
        },
        |tape| {
            let mut fs = SimFs::new(SimFsFaults::clean());
            fs.create_dir_all("/wm").unwrap();
            fs.write_atomic("/wm/state.json", json1.as_bytes()).unwrap();
            fs.write_atomic("/wm/state.json", json2.as_bytes()).unwrap();
            fs.crash_from(tape);
            let bytes = fs.read("/wm/state.json").unwrap();
            serde_json::from_slice::<WmSnapshot>(&bytes).is_ok_and(|s| s == snap1 || s == snap2)
        },
    );
    atomic_proof.assert_ok();

    // 3. Counterfactual: naive in-place overwrite tears under 512 B crash loss and shrinks via
    //    `glyph_verify::check` + ShortLex to a reproducible `bt1_` token!
    let mut naive_prop = |tape: &mut Tape| {
        let mut fs = SimFs::new(SimFsFaults::clean());
        fs.create_dir_all("/wm").unwrap();
        fs.write_atomic("/wm/state.json", json1.as_bytes()).unwrap();
        // Bug: overwrite in place without temp + fsync + atomic rename!
        let fd = fs.open("/wm/state.json", OpenHow::read_write()).unwrap();
        fs.write_fd(fd, json2.as_bytes()).unwrap();
        fs.close(fd).unwrap();
        fs.crash_from(tape);
        let bytes = fs.read("/wm/state.json").unwrap();
        serde_json::from_slice::<WmSnapshot>(&bytes).is_ok_and(|s| s == snap1 || s == snap2)
    };
    let naive_verdict = check(
        &TrialOptions {
            name: "wm_snapshot_naive_overwrite".to_owned(),
            seed: 42,
            trials: 64,
            shrink_replays: 256,
            ..TrialOptions::default()
        },
        &mut naive_prop,
    );
    let Proof::Violated {
        witness: Witness::Tape(tw),
        ..
    } = naive_verdict
    else {
        panic!("expected naive overwrite to tear under SimFs crash");
    };
    assert!(tw.token.starts_with("bt1_"));
    // Strict replay of shrunk `bt1_` token reproduces the exact JSON corruption.
    let replayed = check(
        &TrialOptions {
            name: "wm_snapshot_naive_overwrite".to_owned(),
            replay: tw.token,
            ..TrialOptions::default()
        },
        &mut naive_prop,
    );
    assert!(replayed.is_violated());
}

// ── 5. Fail-First Counterfactual Gate (`break_gate::assert_all_break`) ─────────────────────────
//
// Verifies that each verification engine in this file catches injected faults with the exact
// pinned `FailureKind`:
// - m1–m3: deliberate model-checker & Tarjan SCC liveness faults in `WmKernelModel`
// - m4: deliberate SUT-wrapper drift caught by `try_refine_out`
// - m5: non-atomic `SimFs` snapshot overwrite caught by `glyph-verify/sim` ShortLex PBT
// - m6: direct flag corruption on live `WmState` caught by `check_wm_invariants`

#[test]
fn wm_verify_break_gate_catches_injected_regressions() {
    // Mutant 1: closing focused window leaves dangling seat focus.
    let m1_model = WmKernelModel {
        bug_dangling_focus: true,
        ..WmKernelModel::default()
    };
    let m1_proof = spec(m1_model)
        .try_explore(&ExploreOptions {
            name: "m1_dangling_focus".to_owned(),
            ..ExploreOptions::default()
        })
        .verdict;

    // Mutant 2: dropping EndResize creates a fair livelock / stuck `resizing` lasso.
    let m2_model = WmKernelModel {
        bug_drop_end_resize: true,
        ..WmKernelModel::default()
    };
    let m2_sp = spec(m2_model);
    let m2_space = m2_sp.explore(&ExploreOptions {
        name: "m2_stuck_resize".to_owned(),
        ..ExploreOptions::default()
    });
    let m2_proof = m2_sp.try_liveness_of(
        &m2_space,
        &[Property::AlwaysEventually {
            pred: WmPred::NoActiveResize,
        }],
        &[Fairness::Weak {
            law: WmLaw::EndResize,
        }],
        &LivenessOptions {
            name: "m2_stuck_resize_liveness".to_owned(),
        },
    );

    // Mutant 3: entering fullscreen without clearing floating flag violates fullscreen_floating.
    let m3_model = WmKernelModel {
        bug_allow_floating_fullscreen: true,
        ..WmKernelModel::default()
    };
    let m3_proof = spec(m3_model)
        .try_explore(&ExploreOptions {
            name: "m3_fullscreen_floating".to_owned(),
            ..ExploreOptions::default()
        })
        .verdict;

    // Mutant 4: broken SUT ignores ToggleFloating -> caught by live `try_refine_out` ConformDrift.
    let clean_sp = spec(WmKernelModel::default());
    let clean_space = clean_sp.explore(&ExploreOptions::default());
    let mut broken_sut = RealWmSut::new(true);
    let m4_proof = clean_sp.try_refine_out(
        &clean_space,
        &mut broken_sut,
        &RefineOptions {
            name: "m4_sut_drift".to_owned(),
            ..RefineOptions::default()
        },
        |&obs| obs,
        |_expected, _act, sut| check_wm_invariants(&sut.wm).is_ok(),
    );

    // Mutant 5: non-atomic snapshot write tears under SimFs 512 B power loss -> caught by PBT.
    let (_wm1, json1) = make_sample_wm_json(2, false);
    let (_wm2, json2) = make_sample_wm_json(5, true);
    let snap1: WmSnapshot = serde_json::from_str(&json1).unwrap();
    let snap2: WmSnapshot = serde_json::from_str(&json2).unwrap();
    let m5_proof = check(
        &TrialOptions {
            name: "m5_non_atomic_snapshot".to_owned(),
            seed: 42,
            trials: 64,
            shrink_replays: 128,
            ..TrialOptions::default()
        },
        |tape| {
            let mut fs = SimFs::new(SimFsFaults::clean());
            fs.create_dir_all("/wm").unwrap();
            fs.write_atomic("/wm/state.json", json1.as_bytes()).unwrap();
            let fd = fs.open("/wm/state.json", OpenHow::read_write()).unwrap();
            fs.write_fd(fd, json2.as_bytes()).unwrap();
            fs.close(fd).unwrap();
            fs.crash_from(tape);
            let bytes = fs.read("/wm/state.json").unwrap();
            serde_json::from_slice::<WmSnapshot>(&bytes).is_ok_and(|s| s == snap1 || s == snap2)
        },
    );

    // Mutant 6: live `check_wm_invariants` oracle catches corrupted live `WmState` focus flags.
    let m6_proof = check(
        &TrialOptions {
            name: "m6_corrupted_focus_flag".to_owned(),
            trials: 4,
            ..TrialOptions::default()
        },
        |_tape| {
            let mut wm = WmState::new();
            let _ = wm.add_output("dp-1", (1280.0, 800.0), 1.0);
            let w1 = wm
                .open_window(WindowSpec::new(SurfaceId(1), "a", "term"))
                .unwrap();
            // Inject corruption: clear flags.focused while seat.keyboard_focus still points to w1.
            wm.windows.get_mut(&w1).unwrap().flags.focused = false;
            check_wm_invariants(&wm).is_ok()
        },
    );

    assert_all_break(&[
        breaks(
            "dangling_focus_on_close",
            &m1_proof,
            BreakOptions::default()
                .op("focus")
                .kind(FailureKind::Custom("dangling_focus".to_owned())),
        ),
        breaks(
            "stuck_resize_drag_liveness",
            &m2_proof,
            BreakOptions::default().kind(FailureKind::Liveness),
        ),
        breaks(
            "fullscreen_and_floating_overlap",
            &m3_proof,
            BreakOptions::default()
                .op("fullscreen")
                .kind(FailureKind::Custom("fullscreen_floating".to_owned())),
        ),
        breaks(
            "sut_ignores_toggle_floating",
            &m4_proof,
            BreakOptions::default().kind(FailureKind::ConformDrift),
        ),
        breaks(
            "non_atomic_wm_snapshot_overwrite",
            &m5_proof,
            BreakOptions::default().kind(FailureKind::Property),
        ),
        breaks(
            "live_wm_oracle_catches_focus_flag_drift",
            &m6_proof,
            BreakOptions::default().kind(FailureKind::Property),
        ),
    ]);
}
