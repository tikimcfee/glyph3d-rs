//! `WmState` actions end to end: focus and moves across workspaces, dynamic workspaces,
//! fullscreen over struts, floating, layer-shell exclusive zones, picking (tilted slabs
//! included), configures, view easing, and the v1 store.
use glam::Quat;

use super::*;
use crate::layer::{KeyboardInteractivity, LayerAnchor, LayerZ};
use crate::layout::{GutterOrientation, LayoutEngine, Side};

const OUT: (f32, f32) = (1000.0, 600.0);

/// A 1000 x 600 output, gap and pad 10, fit-only scrolling, effects drained.
fn wm() -> (WmState, OutputId, WorkspaceId) {
    let mut s = WmState::new();
    s.gap = 10.0;
    s.pad = 10.0;
    s.centering = Centering::Never;
    let (o, w) = s.add_output("main", OUT, 1.0);
    s.drain_effects();
    (s, o, w)
}

fn open(s: &mut WmState, n: u64) -> WindowId {
    s.open_window(WindowSpec::new(SurfaceId(n), format!("w{n}"), "test"))
        .expect("opens")
}

fn close(a: f32, b: f32) {
    assert!((a - b).abs() < 1e-3, "{a} != {b}");
}

/// An ortho pick ray through output-local screen pixel `(x, y)` (output at the origin).
fn ortho_ray(x: f32, y: f32) -> Ray3D {
    Ray3D::new(Vec3::new(x, -y, 1000.0), Vec3::NEG_Z)
}

fn settle(s: &mut WmState) {
    for _ in 0..200 {
        if !s.tick(1.0 / 60.0) {
            break;
        }
    }
}

fn configures(effects: &[WmEffect]) -> Vec<WindowId> {
    effects
        .iter()
        .filter_map(|e| match e {
            WmEffect::ConfigureWindow { window, .. } => Some(*window),
            _ => None,
        })
        .collect()
}

fn ws_of(s: &WmState, id: WindowId) -> WorkspaceId {
    s.window_workspace[&id]
}

fn workspaces(s: &WmState, o: OutputId) -> Vec<WorkspaceId> {
    s.outputs[&o].workspaces.clone()
}

// --- opening, configures, dynamic workspaces ---

#[test]
fn opening_windows_focuses_them_and_configures_each_once() {
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::FocusChanged {
        previous: None,
        current: Some(a),
    }));
    assert_eq!(configures(&fx), vec![a]);
    // First lone window fills 100% of usable width (980), then opening b divides 50/50 (485).
    close(s.windows[&a].bounds.width, 980.0);
    let b = open(&mut s, 11);
    assert_eq!(s.focused_window(), Some(b));
    assert!(s.windows[&b].flags.focused && !s.windows[&a].flags.focused);
    // Both halves of the working width: 485 wide, 580 tall.
    close(s.windows[&a].bounds.width, 485.0);
    close(s.windows[&b].bounds.height, 580.0);
    // A relayout that changes nothing sends nothing.
    s.drain_effects();
    s.relayout_all();
    assert!(configures(&s.drain_effects()).is_empty());
    // The first row is in use, so a +1 empty viewport trails right AND a +1 empty row trails below.
    let grid = s.workspace_grid(o);
    assert_eq!(grid.len(), 2);
    assert_eq!(grid[0].len(), 2);
    assert_eq!(grid[0][0], w1);
    assert!(s.workspaces[&grid[0][1]].is_empty());
    assert_eq!(grid[1].len(), 1);
    assert!(s.workspaces[&grid[1][0]].is_empty());
}

#[test]
fn a_window_opened_on_an_inactive_workspace_does_not_take_the_focus() {
    let (mut s, o, _) = wm();
    let a = open(&mut s, 10);
    let below = s.workspace_grid(o)[1][0];
    let mut spec = WindowSpec::new(SurfaceId(11), "b", "test");
    spec.workspace = Some(below);
    let b = s.open_window(spec).unwrap();
    assert_eq!(s.focused_window(), Some(a));
    assert_eq!(ws_of(&s, b), below);
    assert_eq!(s.workspace_grid(o).len(), 3, "a new trailing empty row");
    assert_eq!(
        s.workspace_grid(o)[1].len(),
        2,
        "row 1 gets a +1 empty right"
    );
}

#[test]
fn commits_acknowledge_pending_configures() {
    let (mut s, _, _) = wm();
    let a = open(&mut s, 10);
    let serial = s.windows[&a].pending_configure.unwrap().serial;
    assert!(s.commit_surface(SurfaceId(10), Some(serial), (485.0, 580.0)));
    assert!(s.windows[&a].pending_configure.is_none());
    assert_eq!(s.windows[&a].acked_serial, serial);
    assert!(!s.commit_surface(SurfaceId(99), None, (1.0, 1.0)));
}

fn damaged(s: &mut WmState) -> bool {
    s.drain_effects()
        .iter()
        .any(|e| matches!(e, WmEffect::Damage { .. }))
}

#[test]
fn new_contents_of_a_window_no_output_shows_damage_nothing() {
    let (mut s, o, _) = wm();
    let shown = open(&mut s, 10);
    let below = s.workspace_grid(o)[1][0];
    let mut spec = WindowSpec::new(SurfaceId(11), "elsewhere", "test");
    spec.workspace = Some(below);
    let hidden = s.open_window(spec).unwrap();
    assert!(s.window_shown(shown) && !s.window_shown(hidden));
    // Both have committed once at their size: what follows is new contents only.
    assert!(s.commit_surface(SurfaceId(10), None, (400.0, 300.0)));
    assert!(s.commit_surface(SurfaceId(11), None, (400.0, 300.0)));
    s.drain_effects();

    assert!(s.commit_surface(SurfaceId(10), None, (400.0, 300.0)));
    assert!(damaged(&mut s), "a shown window's new contents are drawn");
    assert!(!s.commit_surface(SurfaceId(11), None, (400.0, 300.0)));
    assert!(!damaged(&mut s), "a workspace nobody is shown was redrawn");

    // Its size is layout's to read, shown or not.
    assert!(s.commit_surface(SurfaceId(11), None, (410.0, 300.0)));
    assert!(damaged(&mut s));

    // In overview every workspace is on screen.
    s.dispatch(WmAction::ToggleOverview);
    s.drain_effects();
    assert!(s.window_shown(hidden));
    assert!(s.commit_surface(SurfaceId(11), None, (410.0, 300.0)));
    assert!(damaged(&mut s));
    s.dispatch(WmAction::ToggleOverview);
    s.drain_effects();
    assert!(!s.commit_surface(SurfaceId(11), None, (410.0, 300.0)));

    // Shown again once its workspace is.
    s.dispatch(WmAction::FocusWindow(hidden));
    s.drain_effects();
    assert!(s.window_shown(hidden) && !s.window_shown(shown));
    assert!(s.commit_surface(SurfaceId(11), None, (410.0, 300.0)));
    assert!(!s.commit_surface(SurfaceId(10), None, (400.0, 300.0)));
}

#[test]
fn a_tab_behind_another_damages_nothing_with_new_contents() {
    let (mut s, _, _) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    // One column, tabbed: b in front, a behind it.
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    s.dispatch(WmAction::ToggleTabbed);
    assert!(s.windows[&b].visible && !s.windows[&a].visible);
    s.commit_surface(SurfaceId(10), None, (400.0, 300.0));
    s.commit_surface(SurfaceId(11), None, (400.0, 300.0));
    s.drain_effects();

    assert!(s.commit_surface(SurfaceId(11), None, (400.0, 300.0)));
    assert!(damaged(&mut s));
    assert!(!s.commit_surface(SurfaceId(10), None, (400.0, 300.0)));
    assert!(!damaged(&mut s));
}

#[test]
fn unnamed_workspaces_are_numbered_by_position() {
    let (mut s, o, w1) = wm();
    let first = open(&mut s, 10);
    s.dispatch(WmAction::SwitchWorkspaceIndex(1));
    open(&mut s, 11);
    s.dispatch(WmAction::SwitchWorkspaceIndex(2));
    open(&mut s, 12);
    // The first workspace empties and goes: the others move up, and none shares a number.
    s.dispatch(WmAction::CloseWindow(first));
    let names = |s: &WmState| -> Vec<String> {
        workspaces(s, o)
            .iter()
            .map(|id| s.workspaces[id].name.clone())
            .collect()
    };
    assert!(!workspaces(&s, o).contains(&w1));
    assert_eq!(names(&s), ["1", "1.2", "2", "2.2", "3"]);
}

#[test]
fn empty_unnamed_workspaces_vanish_once_left_and_named_ones_stay() {
    let (mut s, o, w1) = wm();
    open(&mut s, 10);
    s.dispatch(WmAction::CreateWorkspace {
        output: o,
        name: "notes".into(),
    });
    let notes = s.active_workspace().unwrap();
    assert!(s.workspaces[&notes].named);
    assert_eq!(s.workspace_grid(o).len(), 3);
    assert_eq!(
        s.workspace_grid(o)[1][0],
        notes,
        "before the trailing empty row"
    );
    // Unnamed: switch to the trailing empty row and away again; it stays last.
    s.dispatch(WmAction::SwitchWorkspaceIndex(2));
    s.dispatch(WmAction::SwitchWorkspace(w1));
    assert_eq!(
        s.workspace_grid(o).len(),
        3,
        "named notes kept, one trailing row"
    );
    // Close the only window of the first workspace, then leave it: it goes.
    s.dispatch(WmAction::CloseFocused);
    s.dispatch(WmAction::SwitchWorkspace(notes));
    let list = workspaces(&s, o);
    assert!(!list.contains(&w1));
    assert!(!s.workspaces.contains_key(&w1));
    assert_eq!(list[0], notes);
    assert_eq!(list.len(), 2);
}

// --- focus and the view ---

#[test]
fn focus_moves_across_columns_and_the_view_eases_after_it() {
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    let _b = open(&mut s, 11);
    let _c = open(&mut s, 12);
    let _d = open(&mut s, 13);
    let _e = open(&mut s, 14);
    // 6th column overflows past MIN_SPLIT_COL_PX (180), pushing target_view_offset > 0!
    let f = open(&mut s, 15);
    let target = s.workspaces[&w1].target_view_offset;
    assert!(
        target > 100.0,
        "expected overflow view_offset, got {target}"
    );
    assert!(s.tick(1.0 / 60.0), "still easing");
    settle(&mut s);
    close(s.workspaces[&w1].view_offset, target);
    // In default `CameraPan`, tiled window `f` stays at its fixed world X (`f.local_rect.x`).
    let f_local_x = s.windows[&f].local_rect.x;
    close(s.windows[&f].pose.translation.x, f_local_x);
    // Switching to `RowSlide` slides `f` left by `view_offset`.
    let mut rs_cfg = s.config();
    rs_cfg.navigation_mode = NavigationMode::RowSlide;
    s.apply_config(rs_cfg);
    close(s.windows[&f].pose.translation.x, f_local_x - target);
    let mut cp_cfg = s.config();
    cp_cfg.navigation_mode = NavigationMode::CameraPan;
    s.apply_config(cp_cfg);
    s.drain_effects();
    s.dispatch(WmAction::FocusFirst);
    assert_eq!(s.focused_window(), Some(a));
    close(s.workspaces[&w1].target_view_offset, 0.0);
    for _ in 0..5 {
        s.dispatch(WmAction::FocusDir(Direction::Right));
    }
    assert_eq!(s.focused_window(), Some(f));
    // Stepping right past the last column enters the row's +1 empty viewport.
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.focused_window(), None);
    assert!(s.active_viewport_is_empty());
    assert_eq!(s.active_grid_pos(o), Some((0, 1)));
    // Another Right stops cleanly at the outer edge.
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.active_grid_pos(o), Some((0, 1)));
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::Damage { output: o }));
    // Return left onto f and check easing re-places without configuring.
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(f));
    s.dispatch(WmAction::FocusFirst);
    s.drain_effects();
    s.tick(1.0 / 60.0);
    assert!(configures(&s.drain_effects()).is_empty());
}

#[test]
fn focus_up_and_down_past_a_column_cross_workspaces_on_the_output() {
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::MoveDir(Direction::Down));
    let w2 = ws_of(&s, b);
    assert_ne!(w2, w1);
    s.drain_effects();
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(s.active_workspace(), Some(w1));
    assert_eq!(s.focused_window(), Some(a));
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::WorkspaceChanged {
        output: o,
        workspace: w1
    }));
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(s.active_workspace(), Some(w1), "nothing above the first");
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.focused_window(), Some(b));
    // Down again reaches the trailing empty workspace, focusing nothing.
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.focused_window(), None);
    assert!(s.workspaces[&s.active_workspace().unwrap()].is_empty());
}

#[test]
fn focus_window_switches_to_its_workspace() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::MoveDir(Direction::Down));
    s.dispatch(WmAction::FocusWindow(a));
    assert_eq!(s.active_workspace(), Some(w1));
    assert_eq!(s.focused_window(), Some(a));
    s.dispatch(WmAction::FocusWindow(b));
    assert_eq!(s.active_workspace(), Some(ws_of(&s, b)));
}

// --- moves and column edits ---

#[test]
fn move_down_past_the_column_carries_the_window_to_the_workspace_below() {
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::MoveDir(Direction::Down));
    let w2 = ws_of(&s, b);
    assert_eq!(s.workspace_grid(o)[1][0], w2);
    assert_eq!(s.active_workspace(), Some(w2));
    assert_eq!(s.focused_window(), Some(b));
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![a]);
    assert_eq!(s.workspace_grid(o).len(), 3, "a new trailing empty row");
    // Up brings it back; the emptied workspace is no longer last-and-active, so it goes.
    s.dispatch(WmAction::MoveDir(Direction::Up));
    assert_eq!(ws_of(&s, b), w1);
    assert_eq!(s.workspace_grid(o).len(), 2);
    assert!(!s.workspaces.contains_key(&w2));
}

#[test]
fn move_left_and_right_reorder_columns() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::MoveDir(Direction::Left));
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![b, a]);
    assert!(s.windows[&b].local_rect.x < s.windows[&a].local_rect.x);
}

#[test]
fn consume_expel_tabbed_and_sizes_dispatch_to_the_focused_strip() {
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    // Stacked: a over b in one column, b still focused.
    assert_eq!(s.focused_window(), Some(b));
    close(s.windows[&a].local_rect.x, s.windows[&b].local_rect.x);
    close(s.windows[&b].bounds.height, 285.0);
    s.dispatch(WmAction::ToggleTabbed);
    assert!(s.windows[&b].visible && !s.windows[&a].visible);
    close(s.windows[&b].bounds.height, 580.0);
    // A hidden tab is never picked, even where it lies.
    let hit = s.hit_test_ray(o, ortho_ray(100.0, 300.0));
    assert_eq!(hit.target, HitTarget::Window(b));
    s.dispatch(WmAction::ToggleTabbed);
    s.dispatch(WmAction::ConsumeOrExpel(Side::Right));
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![a, b]);
    s.dispatch(WmAction::CycleWidthPreset { forward: true });
    close(s.windows[&b].bounds.width, (990.0 * 2.0 / 3.0) - 10.0);
    s.dispatch(WmAction::ToggleFullWidth);
    close(s.windows[&b].bounds.width, 980.0);
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    s.dispatch(WmAction::CycleHeightPreset { forward: false });
    close(s.windows[&b].bounds.height, (590.0 / 3.0) - 10.0);
}

// --- fullscreen ---

#[test]
fn fullscreen_fills_the_output_over_struts_and_restores_the_view() {
    let (mut s, o, w1) = wm();
    s.add_layer_surface(
        o,
        SurfaceId(900),
        LayerZ::Top,
        LayerAnchor::TOP_BAR,
        (0.0, 30.0),
        [0.0; 4],
        30.0,
        KeyboardInteractivity::None,
    );
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    s.dispatch(WmAction::FocusWindow(c));
    settle(&mut s);
    let saved = s.workspaces[&w1].target_view_offset;
    s.dispatch(WmAction::FocusWindow(b));
    s.drain_effects();
    s.dispatch(WmAction::ToggleFullscreen);
    // b stays in a's column without mutating strip columns, and fills the whole output from y = 0.
    let ws = &s.workspaces[&w1];
    assert_eq!(ws.fullscreen_window, Some(b));
    assert_eq!(ws.saved_view_offset(), Some(saved));
    assert_eq!(ws.layout.windows(), vec![a, b, c]);
    let win = &s.windows[&b];
    close(win.bounds.width, 1000.0);
    close(win.bounds.height, 600.0);
    close(win.pose.translation.x, 0.0);
    close(win.pose.translation.y, 0.0);
    close(win.pose.translation.z, FULLSCREEN_Z_LIFT);
    assert!(win.flags.fullscreen);
    let fx = s.drain_effects();
    assert!(fx.iter().any(|e| matches!(e,
        WmEffect::ConfigureWindow { window, configure, .. }
            if *window == b && configure.flags.fullscreen && configure.width == 1000.0)));
    // It is picked over the strip, under the bar's strut too.
    assert_eq!(
        s.hit_test_ray(o, ortho_ray(900.0, 10.0)).target,
        HitTarget::Window(b)
    );
    // Focus moving away does not carry fullscreen along: b keeps it, shown again on return.
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.focused_window(), Some(c));
    assert_eq!(s.workspaces[&w1].fullscreen_window, Some(b));
    assert!(!s.windows[&c].flags.fullscreen && !s.windows[&b].flags.fullscreen);
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert!(s.windows[&b].flags.fullscreen);
    s.dispatch(WmAction::ToggleFullscreen);
    let ws = &s.workspaces[&w1];
    assert_eq!(ws.fullscreen_window, None);
    close(ws.target_view_offset, saved);
    assert!(!s.windows[&b].flags.fullscreen);
    // b remains stacked below a in Col0 (same X, half of the 550px working height minus 10px gap).
    close(s.windows[&b].local_rect.x, s.windows[&a].local_rect.x);
    close(
        s.windows[&b].bounds.height,
        (600.0 - 30.0 - 20.0 - 10.0) / 2.0,
    );
}

#[test]
fn closing_a_fullscreen_window_clears_the_slot() {
    let (mut s, _, w1) = wm();
    open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::ToggleFullscreen);
    s.dispatch(WmAction::CloseWindow(b));
    assert_eq!(s.workspaces[&w1].fullscreen_window, None);
    assert_eq!(s.workspaces[&w1].saved_view_offset(), None);
}

// --- floating ---

#[test]
fn floating_windows_leave_the_strip_and_are_picked_first() {
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::ToggleFloating);
    let ws = &s.workspaces[&w1];
    assert_eq!(ws.layout.windows(), vec![a]);
    assert_eq!(ws.floating, vec![b]);
    assert!(s.windows[&b].flags.floating);
    assert_eq!(s.focused_window(), Some(b));
    // Centred in the working area, in front of the strip.
    let rect = s.windows[&b].floating_rect.unwrap();
    close(rect.center().x, 500.0);
    close(rect.center().y, 300.0);
    assert!(s.windows[&b].pose.translation.z >= FLOATING_Z_LIFT);
    // Over a (now alone, at 10..495), the floating window wins.
    let hit = s.hit_test_ray(o, ortho_ray(rect.x + 5.0, 300.0));
    assert!(rect.x + 5.0 < 495.0);
    assert_eq!(hit.target, HitTarget::Window(b));
    close(hit.local_pos.x, 5.0);
    // Moves nudge it; any focus direction returns to the strip.
    s.dispatch(WmAction::MoveDir(Direction::Right));
    close(s.windows[&b].floating_rect.unwrap().x, rect.x + FLOAT_NUDGE);
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(s.focused_window(), Some(a));
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ToggleFloating);
    let ws = &s.workspaces[&w1];
    assert_eq!(ws.layout.windows(), vec![a, b]);
    assert!(ws.floating.is_empty());
    assert!(!s.windows[&b].flags.floating);
}

#[test]
fn closing_restores_focus_by_the_strip_rules() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    s.dispatch(WmAction::FocusWindow(a));
    // n opened from a: closing it straight away goes back to a.
    let n = open(&mut s, 13);
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![a, n, b, c]);
    s.drain_effects();
    s.dispatch(WmAction::CloseFocused);
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::CloseSurface {
        window: n,
        surface: SurfaceId(13)
    }));
    assert!(fx.contains(&WmEffect::FocusChanged {
        previous: Some(n),
        current: Some(a)
    }));
    assert!(!s.windows.contains_key(&n));
    assert!(!s.window_workspace.contains_key(&n));
    assert!(!s.surface_window.contains_key(&SurfaceId(13)));
    assert!(!s.seat.focus_history.contains(&n));
    // Closing an unfocused window leaves the focus alone.
    s.dispatch(WmAction::CloseWindow(c));
    assert_eq!(s.focused_window(), Some(a));
    assert!(!s.close_window(c), "already gone");
    // A floating window closes out of its layer.
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::CloseFocused);
    assert!(s.workspaces[&w1].floating.is_empty());
    assert_eq!(s.focused_window(), Some(a));
}

// --- layer shell ---

#[test]
fn exclusive_zones_shrink_the_working_area_and_announce_it() {
    let (mut s, o, _) = wm();
    let a = open(&mut s, 10);
    s.drain_effects();
    s.dispatch(WmAction::AddLayerSurface {
        output: o,
        surface: SurfaceId(900),
        layer: LayerZ::Top,
        anchor: LayerAnchor::TOP_BAR,
        size: (0.0, 30.0),
        margin: [0.0; 4],
        exclusive_zone: 30.0,
        keyboard: KeyboardInteractivity::Exclusive,
    });
    let bar = *s.layers.keys().next().unwrap();
    let shrunk = Rect2D::new(0.0, 30.0, 1000.0, 570.0);
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::WorkingAreaChanged {
        output: o,
        working_area: shrunk
    }));
    // The window moved below the bar and lost the bar's height.
    close(s.windows[&a].pose.translation.y, -(30.0 + 10.0));
    close(s.windows[&a].bounds.height, 550.0);
    assert!(configures(&fx).contains(&a));
    s.dispatch(WmAction::SetLayerVisible {
        id: bar,
        visible: false,
    });
    assert!(s.drain_effects().contains(&WmEffect::WorkingAreaChanged {
        output: o,
        working_area: Rect2D::new(0.0, 0.0, 1000.0, 600.0)
    }));
    s.dispatch(WmAction::SetLayerVisible {
        id: bar,
        visible: true,
    });
    assert_eq!(s.working_area(o), shrunk);
    s.dispatch(WmAction::RemoveLayerSurface(bar));
    assert!(s.layers.is_empty());
    assert_eq!(s.working_area(o).height, 600.0);
}

#[test]
fn screen_picks_try_top_layers_then_windows_then_background_layers() {
    let (mut s, o, _) = wm();
    let a = open(&mut s, 10);
    let bar = s
        .add_layer_surface(
            o,
            SurfaceId(900),
            LayerZ::Top,
            LayerAnchor::TOP_BAR,
            (0.0, 30.0),
            [0.0; 4],
            0.0,
            KeyboardInteractivity::None,
        )
        .unwrap();
    let wallpaper = s
        .add_layer_surface(
            o,
            SurfaceId(901),
            LayerZ::Background,
            LayerAnchor {
                top: true,
                bottom: true,
                left: true,
                right: true,
            },
            (0.0, 0.0),
            [0.0; 4],
            0.0,
            KeyboardInteractivity::None,
        )
        .unwrap();
    // The bar overlaps the window (no exclusive zone): the bar wins.
    let p = Vec2::new(100.0, 20.0);
    let hit = s.hit_test_screen(o, p, ortho_ray(p.x, p.y));
    assert_eq!(hit.target, HitTarget::Layer(bar));
    close(hit.local_pos.y, 20.0);
    close(hit.distance, 0.0);
    // Below the bar the window wins over the wallpaper.
    let p = Vec2::new(100.0, 300.0);
    let hit = s.hit_test_screen(o, p, ortho_ray(p.x, p.y));
    assert_eq!(hit.target, HitTarget::Window(a));
    close(hit.local_pos.x, 90.0);
    close(hit.local_pos.y, 290.0);
    // Lone window fills 100% of working width (10..990): (800, 300) hits `a`, while the outer
    // pad margin (5, 300) where no window lies hits the wallpaper.
    let p_win = Vec2::new(800.0, 300.0);
    assert_eq!(
        s.hit_test_screen(o, p_win, ortho_ray(p_win.x, p_win.y))
            .target,
        HitTarget::Window(a)
    );
    let p = Vec2::new(5.0, 300.0);
    let hit = s.hit_test_screen(o, p, ortho_ray(p.x, p.y));
    assert_eq!(hit.target, HitTarget::Layer(wallpaper));
    s.dispatch(WmAction::SetLayerVisible {
        id: wallpaper,
        visible: false,
    });
    let hit = s.hit_test_screen(o, p, ortho_ray(p.x, p.y));
    assert_eq!(hit.target, HitTarget::Empty);
}

// --- 3D picking ---

#[test]
fn a_tilted_slab_is_hit_where_the_ray_meets_its_front_plane() {
    // A 400 x 300 slab turned 30 degrees about Y, anchored at the origin.
    let pose = Transform3D {
        translation: Vec3::ZERO,
        rotation: Quat::from_rotation_y(30f32.to_radians()),
        scale: 1.0,
    };
    let bounds = Bounds3D::volume(400.0, 300.0, 50.0);
    // Aim at local (200, 100 down) from straight in front of the world.
    let target = pose.transform_point(Vec3::new(200.0, -100.0, 0.0));
    let origin = target + Vec3::new(0.0, 0.0, 500.0);
    let ray = Ray3D::new(origin, target - origin);
    let (dist, local) = ray.intersect_slab_front(pose, bounds).expect("hits");
    close(local.x, 200.0);
    close(local.y, 100.0);
    close(dist, 500.0);
    // Past the slab's edge along its own X: a miss.
    let off = pose.transform_point(Vec3::new(420.0, -100.0, 0.0));
    let ray = Ray3D::new(off + Vec3::Z * 500.0, Vec3::NEG_Z);
    assert!(ray.intersect_slab_front(pose, bounds).is_none());
    // Its clip box holds points inside the turned volume and drops those outside it.
    let clip = ClipBox::from_slab(pose, bounds);
    assert!(clip.contains_world(pose.transform_point(Vec3::new(10.0, -10.0, -25.0))));
    assert!(!clip.contains_world(pose.transform_point(Vec3::new(10.0, -10.0, -60.0))));
    assert!(!clip.contains_world(pose.transform_point(Vec3::new(-5.0, -10.0, -25.0))));
    // A world point at the slab's local x = 10 but unrotated lies outside: the box turned too.
    assert!(!clip.contains_world(Vec3::new(390.0, -10.0, -25.0)));
}

#[test]
fn a_window_turned_in_3d_is_picked_through_the_state() {
    let (mut s, o, _) = wm();
    let a = open(&mut s, 10);
    let win = s.windows.get_mut(&a).unwrap();
    win.pose.rotation = Quat::from_rotation_x(-20f32.to_radians());
    let target = win.pose.transform_point(Vec3::new(50.0, -40.0, 0.0));
    let ray = Ray3D::new(
        target + Vec3::new(30.0, 60.0, 400.0),
        Vec3::new(-30.0, -60.0, -400.0),
    );
    let hit = s.hit_test_ray(o, ray);
    assert_eq!(hit.target, HitTarget::Window(a));
    close(hit.local_pos.x, 50.0);
    close(hit.local_pos.y, 40.0);
}

#[test]
fn perspective_and_overview_reach_every_workspace_and_ortho_only_the_active_one() {
    let (mut s, o, _) = wm();
    open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::MoveDir(Direction::Down));
    s.dispatch(WmAction::FocusDir(Direction::Up));
    // b sits a row below: aim straight at it.
    let p = s.windows[&b].pose.translation + Vec3::new(20.0, -20.0, 0.0);
    let ray = Ray3D::new(p + Vec3::Z * 500.0, Vec3::NEG_Z);
    assert_eq!(s.hit_test_ray(o, ray).target, HitTarget::Empty);
    s.drain_effects();
    s.dispatch(WmAction::ToggleOverview);
    assert!(s.drain_effects().contains(&WmEffect::OverviewChanged {
        output: o,
        overview: true
    }));
    assert_eq!(s.hit_test_ray(o, ray).target, HitTarget::Window(b));
    s.dispatch(WmAction::ToggleOverview);
    s.dispatch(WmAction::ToggleProjection);
    assert_eq!(s.projection, CameraProjection::Perspective);
    assert!(s.drain_effects().contains(&WmEffect::ProjectionChanged {
        output: o,
        projection: CameraProjection::Perspective
    }));
    assert_eq!(s.hit_test_ray(o, ray).target, HitTarget::Window(b));
    s.dispatch(WmAction::SetProjection(CameraProjection::Ortho));
    assert_eq!(s.hit_test_ray(o, ray).target, HitTarget::Empty);
}

// --- outputs, tags, drops, meta ---

#[test]
fn resizing_the_output_reconfigures_the_strip() {
    let (mut s, o, _) = wm();
    let a = open(&mut s, 10);
    s.drain_effects();
    s.dispatch(WmAction::ResizeOutput {
        output: o,
        logical_size: (2000.0, 1000.0),
        scale_factor: 2.0,
    });
    // Lone window fills 100% of the resized 2000px working width (2000 - 2*10 = 1980).
    close(s.windows[&a].bounds.width, 1980.0);
    let fx = s.drain_effects();
    assert_eq!(configures(&fx), vec![a]);
    assert!(fx
        .iter()
        .any(|e| matches!(e, WmEffect::WorkingAreaChanged { .. })));
    assert_eq!(s.outputs[&o].scale_factor, 2.0);
}

#[test]
fn workspace_tags_set_and_clear() {
    let (mut s, _, w1) = wm();
    s.dispatch(WmAction::SetWorkspaceTag {
        workspace: w1,
        key: "host".into(),
        value: "a".into(),
    });
    assert_eq!(s.workspaces[&w1].tags["host"], "a");
    s.dispatch(WmAction::SetWorkspaceTag {
        workspace: w1,
        key: "host".into(),
        value: String::new(),
    });
    assert!(s.workspaces[&w1].tags.is_empty());
}

#[test]
fn dropping_a_window_places_it_by_the_strip_rule_on_any_workspace() {
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    s.dispatch(WmAction::FocusWindow(a));
    // Drop c onto a's top edge: it stacks above a.
    s.dispatch(WmAction::DropWindow {
        window: c,
        workspace: w1,
        local_x: 250.0,
        local_y: 20.0,
    });
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![c, a, b]);
    assert_eq!(s.focused_window(), Some(c));
    close(s.windows[&c].local_rect.x, s.windows[&a].local_rect.x);
    // Drop b onto the trailing empty row below: it moves there and that becomes active.
    let below = s.workspace_grid(o)[1][0];
    s.dispatch(WmAction::DropWindow {
        window: b,
        workspace: below,
        local_x: 0.0,
        local_y: 0.0,
    });
    assert_eq!(ws_of(&s, b), below);
    assert_eq!(s.active_workspace(), Some(below));
    assert_eq!(s.focused_window(), Some(b));
    assert_eq!(s.workspace_grid(o).len(), 3);
    // Screen to strip coordinates follow the view offset.
    let (ws, pt) = s.screen_to_strip(o, Vec2::new(100.0, 50.0)).unwrap();
    assert_eq!(ws, below);
    close(pt.x, 100.0 + s.workspaces[&below].view_offset);
}

#[test]
fn window_meta_updates_and_urgency_reconfigures() {
    let (mut s, _, _) = wm();
    let a = open(&mut s, 10);
    s.drain_effects();
    assert!(s.update_window_meta(a, Some("renamed".into()), None, None));
    assert_eq!(s.windows[&a].title, "renamed");
    assert!(configures(&s.drain_effects()).is_empty());
    assert!(s.update_window_meta(a, None, Some("app".into()), Some(true)));
    assert_eq!(s.windows[&a].app_id, "app");
    let fx = s.drain_effects();
    assert!(fx.iter().any(|e| matches!(e,
        WmEffect::ConfigureWindow { window, configure, .. }
            if *window == a && configure.flags.urgent)));
    assert!(!s.update_window_meta(WindowId(999), None, None, None));
}

// --- store ---

#[test]
fn the_snapshot_round_trips_through_v1_json_and_keeps_the_strip_structure() {
    let (mut s, o, w1) = wm();
    open(&mut s, 10);
    let b = open(&mut s, 11);
    open(&mut s, 12);
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    s.dispatch(WmAction::ToggleTabbed);
    s.dispatch(WmAction::SetWorkspaceTag {
        workspace: w1,
        key: "k".into(),
        value: "v".into(),
    });
    let snap = s.snapshot();
    let text = s.save_json().unwrap();
    let back = WmSnapshot::from_json(&text).unwrap();
    assert_eq!(back, snap);
    assert_eq!(back.outputs[0].id, o);
    assert_eq!(back.focused_window, Some(b));
    let ws = back.workspaces.iter().find(|w| w.id == w1).unwrap();
    assert_eq!(ws.tags["k"], "v");
    // The strip's own structure restores into an equal strip.
    let mut strip = StripLayout::new();
    assert!(strip.load_state(ws.layout_state.as_ref().unwrap()));
    assert_eq!(strip.windows(), s.workspaces[&w1].layout.windows());
    assert_eq!(
        strip.save_state(),
        s.workspaces[&w1].layout.save_state(),
        "same columns, tabs, widths"
    );
    let wb = back.windows.iter().find(|w| w.id == b).unwrap();
    assert!(wb.focused);
    close(wb.local_rect.height, 580.0);
}

#[test]
fn clip_box_for_volumetric_slab_keeps_front_sublayers_inside() {
    let pose = Transform3D::from_translation(Vec3::new(20.0, -30.0, 0.0));
    let bounds = Bounds3D::volume(400.0, 300.0, 240.0);
    let clip = ClipBox::from_slab(pose, bounds);
    // Front content/title/frame sublayers at +0.21..+0.9 and deep interior at -200 must be inside.
    assert!(clip.contains_world(Vec3::new(200.0, -150.0, 0.0)));
    assert!(clip.contains_world(Vec3::new(200.0, -150.0, 0.21)));
    assert!(clip.contains_world(Vec3::new(200.0, -150.0, 0.9)));
    assert!(clip.contains_world(Vec3::new(200.0, -150.0, -200.0)));
    // Outside XY or deeper than -depth must be rejected.
    assert!(!clip.contains_world(Vec3::new(500.0, -150.0, 0.0)));
    assert!(!clip.contains_world(Vec3::new(200.0, -150.0, -260.0)));
}

#[test]
fn degenerate_zero_scale_slab_never_hits_or_panics() {
    let pose = Transform3D {
        translation: Vec3::new(5000.0, 5000.0, 0.0),
        rotation: Quat::IDENTITY,
        scale: 0.0,
    };
    let bounds = Bounds3D::flat(200.0, 200.0);
    let clip = ClipBox::from_slab(pose, bounds);
    assert!(!clip.contains_world(Vec3::ZERO));
    let ray = Ray3D::new(Vec3::new(0.0, 0.0, 100.0), Vec3::NEG_Z);
    assert!(ray.intersect_slab_front(pose, bounds).is_none());
}

#[test]
fn remove_output_migrates_workspaces_drops_layers_and_cleans_up_last_output() {
    let (mut s, o1, _w1) = wm();
    let a = open(&mut s, 10);
    let (o2, w2) = s.add_output("DP-2", (1280.0, 720.0), 1.0);
    let mut spec = WindowSpec::new(SurfaceId(20), "b", "app");
    spec.workspace = Some(w2);
    let b = s.open_window(spec).expect("open on o2");
    s.add_layer_surface(
        o2,
        SurfaceId(99),
        LayerZ::Top,
        LayerAnchor::TOP_BAR,
        (0.0, 28.0),
        [0.0; 4],
        28.0,
        KeyboardInteractivity::None,
    );
    s.drain_effects();

    // Closing o2 migrates w2 (with b) onto o1, drops o2's layers, and keeps keyboard focus
    // on an active visible window (a on o1's active workspace, not migrated hidden b).
    s.dispatch(WmAction::RemoveOutput(o2));
    assert!(!s.outputs.contains_key(&o2));
    assert!(s.layers.values().all(|l| l.output != o2));
    assert_eq!(s.workspaces[&w2].output, o1);
    assert!(s.windows.contains_key(&a));
    assert!(s.windows.contains_key(&b));
    assert_eq!(s.focused_window(), Some(a));

    // Closing the final output closes all remaining windows and emits CloseSurface.
    s.drain_effects();
    s.dispatch(WmAction::RemoveOutput(o1));
    let effs = s.drain_effects();
    assert!(s.outputs.is_empty());
    assert!(s.workspaces.is_empty());
    assert!(s.windows.is_empty());
    assert!(effs
        .iter()
        .any(|e| matches!(e, WmEffect::CloseSurface { window, .. } if *window == a)));
    assert!(effs
        .iter()
        .any(|e| matches!(e, WmEffect::CloseSurface { window, .. } if *window == b)));
}

#[test]
fn layers_for_output_sorts_by_layer_z_band() {
    let (mut s, o, _) = wm();
    let overlay = s.add_layer_surface(
        o,
        SurfaceId(100),
        LayerZ::Overlay,
        LayerAnchor::CENTER,
        (200.0, 100.0),
        [0.0; 4],
        0.0,
        KeyboardInteractivity::Exclusive,
    );
    let top = s.add_layer_surface(
        o,
        SurfaceId(101),
        LayerZ::Top,
        LayerAnchor::TOP_BAR,
        (0.0, 28.0),
        [0.0; 4],
        28.0,
        KeyboardInteractivity::None,
    );
    let (_, placed) = s.layers_for_output(o);
    assert_eq!(placed.len(), 2);
    assert_eq!(placed[0].id, top.expect("top layer"));
    assert_eq!(placed[1].id, overlay.expect("overlay layer"));
}

// --- M3 Lane C: floating actions, drag_hint_world, restore_snapshot ---

#[test]
fn move_floating_updates_pose_clamps_offscreen_and_skips_configure() {
    let (mut s, o, _) = wm();
    s.add_layer_surface(
        o,
        SurfaceId(900),
        LayerZ::Top,
        LayerAnchor::TOP_BAR,
        (0.0, 30.0),
        [0.0; 4],
        30.0,
        KeyboardInteractivity::None,
    );
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    assert!(!s.is_floating_window(b));
    assert_eq!(s.floating_rect(b), None);

    s.dispatch(WmAction::ToggleFloating);
    assert!(s.is_floating_window(b));
    let initial = s.floating_rect(b).expect("floating rect");
    s.drain_effects();

    // Move within working area: emits Damage, zero ConfigureWindow.
    s.dispatch(WmAction::MoveFloating {
        window: b,
        x: 120.0,
        y: 80.0,
    });
    let r = s.floating_rect(b).expect("moved rect");
    close(r.x, 120.0);
    close(r.y, 80.0);
    close(s.windows[&b].pose.translation.x, 120.0);
    close(s.windows[&b].pose.translation.y, -80.0);
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::Damage { output: o }));
    assert!(
        configures(&fx).is_empty(),
        "MoveFloating must not emit ConfigureWindow"
    );

    // Drag far off the left edge: at least FLOAT_MIN_VISIBLE_PX remains inside working area.
    s.dispatch(WmAction::MoveFloating {
        window: b,
        x: -9999.0,
        y: 80.0,
    });
    let left_r = s.floating_rect(b).unwrap();
    close(left_r.right(), FLOAT_MIN_VISIBLE_PX);

    // Drag far off the right edge: at least FLOAT_MIN_VISIBLE_PX remains visible.
    s.dispatch(WmAction::MoveFloating {
        window: b,
        x: 9999.0,
        y: 80.0,
    });
    let right_r = s.floating_rect(b).unwrap();
    close(right_r.x, OUT.0 - FLOAT_MIN_VISIBLE_PX);

    // Drag above the top bar: clamped to working_area.y (30.0).
    s.dispatch(WmAction::MoveFloating {
        window: b,
        x: 100.0,
        y: -500.0,
    });
    close(s.floating_rect(b).unwrap().y, 30.0);

    // Drag far below bottom: at least FLOAT_MIN_VISIBLE_PX stays visible above bottom.
    s.dispatch(WmAction::MoveFloating {
        window: b,
        x: 100.0,
        y: 9999.0,
    });
    close(s.floating_rect(b).unwrap().y, OUT.1 - FLOAT_MIN_VISIBLE_PX);

    // Non-floating window and NaN coordinates are harmless no-ops.
    let before_a = s.windows[&a].pose;
    s.dispatch(WmAction::MoveFloating {
        window: a,
        x: 50.0,
        y: 50.0,
    });
    assert_eq!(s.windows[&a].pose, before_a);
    let before_b = s.floating_rect(b).unwrap();
    s.dispatch(WmAction::MoveFloating {
        window: b,
        x: f32::NAN,
        y: 100.0,
    });
    assert_eq!(s.floating_rect(b).unwrap(), before_b);
    let _ = initial;
}

#[test]
fn resize_floating_enforces_floor_constraints_output_max_and_configures() {
    let (mut s, o, _) = wm();
    let mut spec = WindowSpec::new(SurfaceId(10), "flt", "test");
    spec.constraints = SizeConstraints {
        min_width: 200.0,
        min_height: 80.0,
        max_width: Some(700.0),
        max_height: Some(500.0),
        step_x: Some(10.0),
        step_y: None,
        aspect_ratio: None,
    };
    let a = s.open_window(spec).unwrap();
    s.dispatch(WmAction::ToggleFloating);
    s.drain_effects();

    // Below min_width / FLOAT_MIN_HEIGHT -> clamped to (200.0, 100.0).
    s.dispatch(WmAction::ResizeFloating {
        window: a,
        x: 50.0,
        y: 60.0,
        width: 50.0,
        height: 40.0,
    });
    let r = s.floating_rect(a).unwrap();
    close(r.x, 50.0);
    close(r.y, 60.0);
    close(r.width, 200.0);
    close(r.height, FLOAT_MIN_HEIGHT);
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::Damage { output: o }));
    assert_eq!(configures(&fx), vec![a]);

    // Resizing to the exact same clamped size emits Damage but no redundant ConfigureWindow.
    s.dispatch(WmAction::ResizeFloating {
        window: a,
        x: 70.0,
        y: 80.0,
        width: 50.0,
        height: 40.0,
    });
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::Damage { output: o }));
    assert!(configures(&fx).is_empty());

    // Step snapping and max_width/max_height constraints apply cleanly.
    s.dispatch(WmAction::ResizeFloating {
        window: a,
        x: 40.0,
        y: 40.0,
        width: 357.0,
        height: 999.0,
    });
    let r2 = s.floating_rect(a).unwrap();
    close(r2.width, 350.0);
    close(r2.height, 500.0);

    // Output max caps unconstrained windows.
    let b = open(&mut s, 11);
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: b,
        x: 0.0,
        y: 0.0,
        width: 5000.0,
        height: 5000.0,
    });
    let rb = s.floating_rect(b).unwrap();
    close(rb.width, OUT.0);
    close(rb.height, OUT.1);
}

#[test]
fn raise_floating_moves_window_to_front_z_and_focuses_it() {
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    s.dispatch(WmAction::ToggleFloating);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::ToggleFloating);
    assert_eq!(s.workspaces[&w1].floating, vec![a, b]);
    assert!(s.windows[&b].pose.translation.z > s.windows[&a].pose.translation.z);
    assert_eq!(s.focused_window(), Some(b));

    s.drain_effects();
    s.dispatch(WmAction::RaiseFloating(a));
    assert_eq!(s.workspaces[&w1].floating, vec![b, a]);
    assert!(s.windows[&a].pose.translation.z > s.windows[&b].pose.translation.z);
    assert_eq!(s.focused_window(), Some(a));
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::FocusChanged {
        previous: Some(b),
        current: Some(a),
    }));
    assert!(fx.contains(&WmEffect::Damage { output: o }));
}

#[test]
fn drag_hint_world_matches_window_pose_across_bar_scroll_and_rows() {
    let (mut s, o, w1) = wm();
    s.add_layer_surface(
        o,
        SurfaceId(900),
        LayerZ::Top,
        LayerAnchor::TOP_BAR,
        (0.0, 28.0),
        [0.0; 4],
        28.0,
        KeyboardInteractivity::None,
    );
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    // Toggle full width on `a` so the strip overflows 1000px and focusing `c` scrolls view_offset > 0.
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::ToggleFullWidth);
    s.dispatch(WmAction::FocusWindow(c));
    // Scroll strip so view_offset != 0.
    settle(&mut s);
    let view_offset = s.workspaces[&w1].view_offset;
    assert!(view_offset > 0.0);

    // Verify strip-to-world parity for placed window `a` in default `CameraPan` mode:
    // tiled windows stay pinned at their true fixed world X (never subtracting `view_offset`).
    assert_eq!(s.navigation_mode, NavigationMode::CameraPan);
    let ws1 = &s.workspaces[&w1];
    let win_a = &s.windows[&a];
    close(
        win_a.pose.translation.x,
        ws1.world_origin.x + win_a.local_rect.x,
    );
    close(
        win_a.pose.translation.y,
        ws1.world_origin.y - win_a.local_rect.y,
    );

    // Dragging `c` onto the top of `a`'s column yields a world-Y-down hint matching `a`'s world top-left.
    let strip_pt = Vec2::new(
        win_a.local_rect.x + win_a.local_rect.width * 0.5,
        win_a.local_rect.y + 5.0,
    );
    let world_hint = s.drag_hint_world(c, w1, strip_pt).expect("drag hint");
    // glyph-compose renders drag_hint with Mat4::from_scale(Vec3::new(1.0, -1.0, 1.0)),
    // mapping (hint.x, hint.y) -> world (hint.x, -hint.y).
    let compose_world_tl = Vec2::new(world_hint.x, -world_hint.y);
    close(compose_world_tl.x, win_a.pose.translation.x);
    close(compose_world_tl.y, win_a.pose.translation.y);
    close(world_hint.width, win_a.local_rect.width);

    // Switching to `RowSlide` slides tiled windows left by `-view_offset` and keeps drag_hint parity.
    let mut rs_cfg = s.config();
    rs_cfg.navigation_mode = NavigationMode::RowSlide;
    s.apply_config(rs_cfg);
    let ws1_rs = &s.workspaces[&w1];
    let win_a_rs = &s.windows[&a];
    close(
        win_a_rs.pose.translation.x,
        ws1_rs.world_origin.x - ws1_rs.view_offset + win_a_rs.local_rect.x,
    );
    let rs_hint = s.drag_hint_world(c, w1, strip_pt).expect("rs drag hint");
    close(rs_hint.x, win_a_rs.pose.translation.x);
    close(-rs_hint.y, win_a_rs.pose.translation.y);

    // Restore default `CameraPan` and verify on a second workspace row (non-zero row_y offset).
    let mut cp_cfg = s.config();
    cp_cfg.navigation_mode = NavigationMode::CameraPan;
    s.apply_config(cp_cfg);
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::MoveDir(Direction::Down));
    let w2 = ws_of(&s, b);
    assert_ne!(w2, w1);
    let win_b = &s.windows[&b];
    let pt2 = Vec2::new(
        win_b.local_rect.x + win_b.local_rect.width * 0.5,
        win_b.local_rect.y + 5.0,
    );
    let hint2 = s.drag_hint_world(c, w2, pt2).expect("row 2 drag hint");
    close(hint2.x, win_b.pose.translation.x);
    close(-hint2.y, win_b.pose.translation.y);
}

#[test]
fn restore_snapshot_reconstructs_workspaces_tabs_widths_floating_and_handles_missing_and_extra() {
    // Build rich source state: 2 workspaces, tabbed column, custom width preset, tags,
    // floating rect, non-zero view_offset, Perspective projection.
    let (mut src, o_src, w1_src) = wm();
    let a = open(&mut src, 10);
    let b = open(&mut src, 11);
    let c = open(&mut src, 12);
    let flt = open(&mut src, 13);

    // Stack a+b as tabbed column and cycle width preset.
    src.dispatch(WmAction::FocusWindow(b));
    src.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    src.dispatch(WmAction::ToggleTabbed);
    src.dispatch(WmAction::CycleWidthPreset { forward: true });
    src.dispatch(WmAction::SetWorkspaceTag {
        workspace: w1_src,
        key: "role".into(),
        value: "code".into(),
    });
    // Float `flt` at an explicit position/size.
    src.dispatch(WmAction::FocusWindow(flt));
    src.dispatch(WmAction::ToggleFloating);
    src.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 210.0,
        y: 110.0,
        width: 360.0,
        height: 240.0,
    });
    // Put `c` on a named second workspace "docs".
    src.dispatch(WmAction::CreateWorkspace {
        output: o_src,
        name: "docs".into(),
    });
    let docs_src = src.active_workspace().unwrap();
    src.dispatch(WmAction::DropWindow {
        window: c,
        workspace: docs_src,
        local_x: 10.0,
        local_y: 10.0,
    });
    src.workspaces.get_mut(&w1_src).unwrap().view_offset = 42.0;
    src.workspaces.get_mut(&w1_src).unwrap().target_view_offset = 42.0;
    src.dispatch(WmAction::SwitchWorkspace(w1_src));
    src.dispatch(WmAction::FocusWindow(b));
    src.dispatch(WmAction::SetProjection(CameraProjection::Perspective));

    let expected_tab_width = src.windows[&b].bounds.width;
    let snap = src.snapshot();

    // Fresh target WM with remapped live IDs + one extra live window `extra` (and `c` missing!).
    let (mut dst, o_dst, _) = wm();
    let la = open(&mut dst, 100);
    let lb = open(&mut dst, 101);
    let lflt = open(&mut dst, 102);
    let extra = open(&mut dst, 103);
    dst.drain_effects();

    let mut remap = BTreeMap::new();
    remap.insert(a, la);
    remap.insert(b, lb);
    remap.insert(flt, lflt);
    // `c` intentionally omitted (missing on reload).

    assert!(dst.restore_snapshot(&snap, &remap));
    let fx = dst.drain_effects();
    assert!(fx.contains(&WmEffect::ProjectionChanged {
        output: o_dst,
        projection: CameraProjection::Perspective,
    }));
    assert!(fx
        .iter()
        .any(|e| matches!(e, WmEffect::WorkspaceChanged { output, .. } if *output == o_dst)));
    assert!(fx.contains(&WmEffect::Damage { output: o_dst }));

    assert_eq!(dst.projection, CameraProjection::Perspective);
    assert_eq!(dst.focused_window(), Some(lb));

    // Active workspace preserved tags, refit view_offset cleanly onto active col 0,
    // tabbed column of [la, lb], and subdivided cleanly to 50/50 when `extra` joined the viewport!
    let active_ws = dst.active_workspace().unwrap();
    assert_eq!(dst.workspaces[&active_ws].tags["role"], "code");
    close(dst.workspaces[&active_ws].view_offset, 0.0);
    close(dst.workspaces[&active_ws].target_view_offset, 0.0);
    assert_eq!(dst.tab_siblings(lb), vec![la, lb]);
    close(dst.windows[&lb].bounds.width, 485.0);
    close(dst.windows[&extra].bounds.width, 485.0);
    assert!(dst.windows[&lb].visible && !dst.windows[&la].visible);
    let _ = expected_tab_width;

    // Floating window restored with its saved floating_rect.
    assert!(dst.is_floating_window(lflt));
    let flt_rect = dst.floating_rect(lflt).expect("restored floating rect");
    close(flt_rect.x, 210.0);
    close(flt_rect.y, 110.0);
    close(flt_rect.width, 360.0);
    close(flt_rect.height, 240.0);

    // Named workspace "docs" survived empty even though `c` was missing.
    assert!(dst
        .workspaces
        .values()
        .any(|ws| ws.named && ws.name == "docs"));

    // Unmapped extra live window was never orphaned: placed safely on active workspace.
    assert_eq!(dst.window_workspace.get(&extra), Some(&active_ws));
    assert!(dst.workspaces[&active_ws].layout.windows().contains(&extra));
}

#[test]
fn restore_snapshot_falls_back_cleanly_on_corrupt_layout_state_and_bad_version() {
    let (mut src, _, _) = wm();
    let a = open(&mut src, 10);
    let b = open(&mut src, 11);
    let mut snap = src.snapshot();

    // Corrupt layout_state JSON in various ways: must never panic and must place a, b in order.
    for corrupt in [
        serde_json::json!("not an object"),
        serde_json::json!({"bogus": 42}),
        serde_json::json!({"columns": "wrong-type"}),
        serde_json::json!({"columns": []}),
    ] {
        snap.workspaces[0].layout_state = Some(corrupt);
        let (mut dst, _, _) = wm();
        let la = open(&mut dst, 20);
        let lb = open(&mut dst, 21);
        let mut remap = BTreeMap::new();
        remap.insert(a, la);
        remap.insert(b, lb);
        assert!(dst.restore_snapshot(&snap, &remap));
        let ws = dst.active_workspace().unwrap();
        assert_eq!(dst.workspaces[&ws].layout.windows(), vec![la, lb]);
    }

    // Unsupported version is rejected without mutating state.
    let (mut dst, _, _) = wm();
    let la = open(&mut dst, 30);
    snap.version = 99;
    let mut remap = BTreeMap::new();
    remap.insert(a, la);
    assert!(!dst.restore_snapshot(&snap, &remap));
    assert_eq!(dst.windows.len(), 1);
}

#[test]
fn restore_snapshot_refits_offscreen_view_offset_clamps_floating_and_isolates_fullscreen() {
    let (mut src, _o_src, w1_src) = wm();
    let a = open(&mut src, 10);
    let b = open(&mut src, 11);
    let flt = open(&mut src, 12);
    src.dispatch(WmAction::FocusWindow(flt));
    src.dispatch(WmAction::ToggleFloating);
    // Scroll far right and save a snapshot with huge offscreen offset + corrupt sub-min floating rect.
    src.workspaces.get_mut(&w1_src).unwrap().view_offset = 4000.0;
    src.workspaces.get_mut(&w1_src).unwrap().target_view_offset = 4000.0;
    let mut snap = src.snapshot();
    if let Some(ws_snap) = snap.workspaces.iter_mut().find(|w| w.id == w1_src) {
        ws_snap.fullscreen_window = Some(b);
    }
    if let Some(flt_snap) = snap.windows.iter_mut().find(|w| w.id == flt) {
        flt_snap.local_rect = Rect2D::new(-9999.0, -9999.0, 0.001, 0.001);
    }

    let (mut dst, _, _) = wm();
    let la = open(&mut dst, 100);
    let lb = open(&mut dst, 101);
    let lflt = open(&mut dst, 102);
    let mut remap = BTreeMap::new();
    remap.insert(a, la);
    remap.insert(b, lb);
    remap.insert(flt, lflt);
    assert!(dst.restore_snapshot(&snap, &remap));

    // Surviving window must NOT sit off-screen at x = -4000; fullscreen sets saved_view_offset.
    let active_ws = dst.active_workspace().unwrap();
    let ws = &dst.workspaces[&active_ws];
    assert!(
        ws.view_offset >= 0.0 && ws.view_offset < 1200.0,
        "restored view_offset should refit onto surviving strip: {}",
        ws.view_offset
    );
    assert_eq!(ws.fullscreen_window, Some(lb));
    assert!(ws.saved_view_offset().is_some());

    // Sub-minimum floating rect must be clamped to >= FLOAT_MIN_* and inside working area.
    let rect = dst.floating_rect(lflt).expect("floating rect");
    assert!(rect.width >= FLOAT_MIN_WIDTH);
    assert!(rect.height >= FLOAT_MIN_HEIGHT);
    assert!(rect.y >= 0.0);
}

#[test]
fn set_window_fullscreen_and_maximized_are_idempotent_and_update_configure_flags() {
    let (mut s, _, _) = wm();
    let a = open(&mut s, 1);
    let b = open(&mut s, 2);
    s.drain_effects();

    // Maximize `a` (even while `b` has focus) -> full-width + flags.maximized = true.
    s.set_window_maximized(a, true);
    assert!(s.windows[&a].flags.maximized);
    assert!(!s.windows[&b].flags.maximized);
    let fx = s.drain_effects();
    assert!(fx.iter().any(|e| matches!(
        e,
        WmEffect::ConfigureWindow { window, configure, .. }
            if *window == a && configure.flags.maximized
    )));

    // Calling set_window_maximized(a, true) again is idempotent (stays maximized).
    s.set_window_maximized(a, true);
    assert!(s.windows[&a].flags.maximized);

    // Fullscreen `a` (even while `b` had focus) -> fullscreen = true, keyboard focus follows `a`,
    // maximized = false; idempotent on repeat.
    s.set_window_fullscreen(a, true);
    assert!(s.windows[&a].flags.fullscreen);
    assert_eq!(s.focused_window(), Some(a));
    assert!(s.windows[&a].flags.focused);
    assert!(!s.windows[&a].flags.maximized);
    s.set_window_fullscreen(a, true);
    assert!(s.windows[&a].flags.fullscreen);

    // Calling set_window_maximized(a, true) while fullscreen exits fullscreen and enters maximized.
    s.set_window_maximized(a, true);
    assert!(!s.windows[&a].flags.fullscreen);
    assert!(s.windows[&a].flags.maximized);

    // Re-enter fullscreen then exit -> returns to maximized; unmaximize clears it.
    s.set_window_fullscreen(a, true);
    assert!(s.windows[&a].flags.fullscreen);
    s.set_window_fullscreen(a, false);
    assert!(!s.windows[&a].flags.fullscreen);
    assert!(s.windows[&a].flags.maximized);
    s.set_window_maximized(a, false);
    assert!(!s.windows[&a].flags.maximized);
}

#[test]
fn apply_config_relayouts_strip() {
    let (mut s, _, _) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let old_b_x = s.windows[&b].pose.translation.x;
    s.drain_effects();

    // Updating gap/pad relayouts and emits ConfigureWindow for affected windows.
    let updated = WmConfig {
        gap: 32.0,
        pad: 24.0,
        ..s.config()
    };
    s.apply_config(updated.clone());
    assert_eq!(s.config(), updated);
    assert_ne!(s.windows[&b].pose.translation.x, old_b_x);
    let fx = s.drain_effects();
    let cfgs = configures(&fx);
    assert!(cfgs.contains(&a) && cfgs.contains(&b));
}

#[test]
fn snap_views_and_force_reconfigure_all_update_every_window() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    // Make col 0 full width so focusing `c` sets target_view_offset != view_offset.
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::ToggleFullWidth);
    s.dispatch(WmAction::FocusWindow(c));
    // Focus c on the right so target_view_offset != view_offset.
    assert_ne!(
        s.workspaces[&w1].view_offset,
        s.workspaces[&w1].target_view_offset
    );
    s.drain_effects();

    // snap_views jumps immediately to target and stops WM view easing.
    assert!(s.snap_views());
    close(
        s.workspaces[&w1].view_offset,
        s.workspaces[&w1].target_view_offset,
    );
    assert!(!s.tick(1.0 / 60.0));
    assert!(!s.snap_views(), "already snapped");

    // snap_views_for_output snaps only workspaces belonging to the named output, leaving active
    // strip-scroll animations on other outputs untouched.
    let (out1, out2_ws) = {
        let out1 = s.workspaces[&w1].output;
        let (_out2, ws2) = s.add_output("out-2", (1000.0, 800.0), 1.0);
        (out1, ws2)
    };
    let mut sb1 = WindowSpec::new(SurfaceId(20), "b1", "term");
    sb1.workspace = Some(out2_ws);
    let b1 = s.open_window(sb1).unwrap();
    let mut sb2 = WindowSpec::new(SurfaceId(21), "b2", "term");
    sb2.workspace = Some(out2_ws);
    let _b2 = s.open_window(sb2).unwrap();
    let mut sb3 = WindowSpec::new(SurfaceId(22), "b3", "term");
    sb3.workspace = Some(out2_ws);
    let b3 = s.open_window(sb3).unwrap();
    s.snap_views();
    // Create active strip-scroll animations on both out1 and out2.
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusWindow(b1));
    s.dispatch(WmAction::ToggleFullWidth);
    s.dispatch(WmAction::FocusWindow(b3));
    let out2_view_before = s.workspaces[&out2_ws].view_offset;
    assert_ne!(out2_view_before, s.workspaces[&out2_ws].target_view_offset);
    assert_ne!(
        s.workspaces[&w1].view_offset,
        s.workspaces[&w1].target_view_offset
    );
    assert!(s.snap_views_for_output(out1));
    close(
        s.workspaces[&w1].view_offset,
        s.workspaces[&w1].target_view_offset,
    );
    assert_eq!(
        s.workspaces[&out2_ws].view_offset, out2_view_before,
        "snap_views_for_output(out1) must leave out2's strip-scroll animation untouched"
    );
    assert!(!s.snap_views_for_output(out1), "out1 already snapped");
    assert!(s.snap_views_for_output(s.workspaces[&out2_ws].output));
    close(
        s.workspaces[&out2_ws].view_offset,
        s.workspaces[&out2_ws].target_view_offset,
    );

    // force_reconfigure_all emits ConfigureWindow for every open window even with unchanged sizes.
    s.drain_effects();
    s.force_reconfigure_all();
    let cfgs = configures(&s.drain_effects());
    assert!(cfgs.contains(&a) && cfgs.contains(&b) && cfgs.contains(&c));
}

#[test]
fn open_window_split_exits_fullscreen_and_fit_all_overview_toggles_cleanly() {
    let (mut s, out, ws) = wm();
    let a = open(&mut s, 10);
    s.dispatch(WmAction::ToggleFullscreen);
    assert_eq!(s.workspaces[&ws].fullscreen_window, Some(a));

    // Vertical split from fullscreen exits fullscreen and places a & b side-by-side (zero jump).
    let b = s
        .open_window_split(
            WindowSpec::new(SurfaceId(11), "b", "term"),
            SplitPlacement::Vertical,
        )
        .expect("vertical split");
    assert_eq!(s.workspaces[&ws].fullscreen_window, None);
    assert_eq!(s.focused_window(), Some(b));
    close(s.workspaces[&ws].target_view_offset, 0.0);
    assert!(s.windows[&b].local_rect.x > s.windows[&a].local_rect.x);

    // Horizontal split stacks c below b in the same column.
    let c = s
        .open_window_split(
            WindowSpec::new(SurfaceId(12), "c", "term"),
            SplitPlacement::Horizontal,
        )
        .expect("horizontal split");
    assert_eq!(s.focused_window(), Some(c));
    close(s.windows[&c].local_rect.x, s.windows[&b].local_rect.x);
    assert!(s.windows[&c].local_rect.y > s.windows[&b].local_rect.y);

    // Repeated vertical splits subdivide 1 -> 2 -> 3 -> 4 side-by-side inside the viewport!
    let d = s
        .open_window_split(
            WindowSpec::new(SurfaceId(13), "d", "term"),
            SplitPlacement::Vertical,
        )
        .expect("3rd column split");
    let e = s
        .open_window_split(
            WindowSpec::new(SurfaceId(14), "e", "term"),
            SplitPlacement::Vertical,
        )
        .expect("4th column split");
    close(s.workspaces[&ws].target_view_offset, 0.0);
    let wa = s.working_area(out);
    for wid in [a, b, c, d, e] {
        let r = s.windows[&wid].local_rect;
        assert!(
            r.x >= 0.0 && r.right() <= wa.width + 1e-2,
            "split window {wid:?} spilled outside working area: {r:?} wa={wa:?}"
        );
    }

    // Overview <-> Fit-All Overview transitions keep Output::overview true when active.
    assert!(!s.outputs[&out].overview && !s.outputs[&out].overview_fit_all);
    s.dispatch(WmAction::ToggleFitAllOverview);
    assert!(s.outputs[&out].overview && s.outputs[&out].overview_fit_all);
    s.dispatch(WmAction::ToggleOverview);
    assert!(s.outputs[&out].overview && !s.outputs[&out].overview_fit_all);
    s.dispatch(WmAction::ToggleFitAllOverview);
    assert!(s.outputs[&out].overview && s.outputs[&out].overview_fit_all);
    s.dispatch(WmAction::ToggleFitAllOverview);
    assert!(!s.outputs[&out].overview && !s.outputs[&out].overview_fit_all);
}

#[test]
fn camera_pan_keeps_all_tiled_world_x_invariant_while_floating_and_fullscreen_follow_view_offset() {
    let (mut s, out, ws) = wm();
    assert_eq!(s.navigation_mode, NavigationMode::CameraPan);
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    let d = open(&mut s, 13);
    let e = open(&mut s, 14);
    let f = open(&mut s, 15);
    // Make cols 0..3 full width so the 6-column strip spans > 3000px and focusing col 5 pans > 1500px.
    for wid in [a, b, c] {
        s.dispatch(WmAction::FocusWindow(wid));
        s.dispatch(WmAction::ToggleFullWidth);
    }
    s.dispatch(WmAction::FocusWindow(f));
    settle(&mut s);

    // Record true fixed world X of all 6 tiled columns while focused on col 5 (view_offset > 1500).
    let vo_right = s.workspaces[&ws].view_offset;
    assert!(
        vo_right > 1500.0,
        "expected large view_offset, got {vo_right}"
    );
    let xs_before: Vec<f32> = [a, b, c, d, e, f]
        .iter()
        .map(|w| s.windows[w].pose.translation.x)
        .collect();

    // Navigate back to col 0 (`Mod+Left` across strip): view_offset changes, EVERY tiled window's
    // world X stays 100% invariant!
    s.dispatch(WmAction::FocusWindow(a));
    settle(&mut s);
    assert!(
        (s.workspaces[&ws].view_offset - vo_right).abs() > 1500.0,
        "view_offset should move back toward col 0"
    );
    let xs_after: Vec<f32> = [a, b, c, d, e, f]
        .iter()
        .map(|w| s.windows[w].pose.translation.x)
        .collect();
    for (i, (x0, x1)) in xs_before.iter().zip(xs_after.iter()).enumerate() {
        close(*x0, *x1);
        assert!(i < 6);
    }

    // Float window `f` while viewing col 5 (view_offset > 1000): its world pose sits inside the
    // panned viewport (`anchor.x + view_offset + rect.x`)!
    s.dispatch(WmAction::FocusWindow(e));
    s.dispatch(WmAction::FocusWindow(f));
    settle(&mut s);
    let vo_at_f = s.workspaces[&ws].view_offset;
    s.dispatch(WmAction::ToggleFloating);
    settle(&mut s);
    let anchor = s.active_output_anchor(out).unwrap();
    let f_rect = s.floating_rect(f).expect("f floating rect");
    close(
        s.windows[&f].pose.translation.x,
        anchor.x + s.workspaces[&ws].view_offset + f_rect.x,
    );
    assert!(vo_at_f > 1000.0);

    // Fullscreen window `e` at panned offset also sits at `anchor.x + view_offset`!
    s.dispatch(WmAction::FocusWindow(e));
    settle(&mut s);
    s.dispatch(WmAction::ToggleFullscreen);
    settle(&mut s);
    close(
        s.windows[&e].pose.translation.x,
        anchor.x + s.workspaces[&ws].view_offset,
    );
}

// --- Viewport interactivity: Option A, 2D growing grid, pivot-rotate, coupled resizing ---

#[test]
fn option_a_mod_return_and_mod_d_parity_and_sidebar_resize_reflow() {
    let (mut s, o, _w1) = wm(); // 1000 x 600, gap=10, pad=10 -> work_w = 980
    let a = open(&mut s, 10);
    close(s.windows[&a].bounds.width, 980.0);

    // Normal spawn (Default) divides 50/50 -> 485 each.
    let b = open(&mut s, 11);
    close(s.windows[&a].bounds.width, 485.0);
    close(s.windows[&b].bounds.width, 485.0);

    // Vertical split (Mod+D) divides 33.3/33.3/33.3 -> exact 100% fill.
    let c = s
        .open_window_split(
            WindowSpec::new(SurfaceId(12), "c", "term"),
            SplitPlacement::Vertical,
        )
        .expect("vertical split");
    let third = (980.0 + 10.0) / 3.0 - 10.0;
    close(s.windows[&a].bounds.width, third);
    close(s.windows[&b].bounds.width, third);
    close(s.windows[&c].bounds.width, third);

    // Close `c` -> remaining `[a, b]` reflow to 50/50.
    s.dispatch(WmAction::CloseWindow(c));
    close(s.windows[&a].bounds.width, 485.0);
    close(s.windows[&b].bounds.width, 485.0);

    // User resizes seam to asymmetric ratio (~68/32).
    s.dispatch(WmAction::ResizeColumnSeam {
        left_col: 0,
        delta_px: 175.0,
    });
    let wa0 = s.windows[&a].bounds.width;
    let wb0 = s.windows[&b].bounds.width;
    close(wa0 + 10.0 + wb0, 980.0);
    let ratio_before = (wa0 + 10.0) / (wb0 + 10.0);

    // Expand a 260px left sidebar: usable_area shrinks to (260, 0, 740, 600), work_w = 720.
    // Both columns reflow cleanly to 100% of 720 while preserving exact user ratio!
    s.drain_effects();
    let sidebar = s
        .add_layer_surface(
            o,
            SurfaceId(900),
            LayerZ::Top,
            LayerAnchor {
                top: true,
                bottom: true,
                left: true,
                right: false,
            },
            (260.0, 0.0),
            [0.0; 4],
            260.0,
            KeyboardInteractivity::None,
        )
        .expect("sidebar");
    let fx = s.drain_effects();
    assert!(configures(&fx).contains(&a) && configures(&fx).contains(&b));
    let wa1 = s.windows[&a].bounds.width;
    let wb1 = s.windows[&b].bounds.width;
    close(wa1 + 10.0 + wb1, 720.0);
    close((wa1 + 10.0) / (wb1 + 10.0), ratio_before);
    // Zero overlap behind sidebar: `a` starts at 260 + pad (270), `b` ends at 1000 - pad (990).
    close(s.windows[&a].pose.translation.x, 270.0);
    close(s.windows[&b].pose.translation.x + wb1, 990.0);

    // Hide sidebar -> expands cleanly back to 980 with identical ratio!
    s.dispatch(WmAction::SetLayerVisible {
        id: sidebar,
        visible: false,
    });
    close(s.windows[&a].bounds.width, wa0);
    close(s.windows[&b].bounds.width, wb0);

    // Close `b` -> sole survivor `a` expands cleanly to 100% (980px)!
    s.dispatch(WmAction::CloseWindow(b));
    close(s.windows[&a].bounds.width, 980.0);
}

#[test]
fn growing_grid_2d_plus_one_empty_viewports_navigation_spawn_and_collapse() {
    let (mut s, o, w0) = wm();
    assert!(s.active_viewport_is_empty());
    assert_eq!(s.active_grid_pos(o), Some((0, 0)));
    assert_eq!(s.workspace_grid(o).len(), 1);
    assert_eq!(s.workspace_grid(o)[0], vec![w0]);

    // Add a 260px left sidebar to also verify 2D grid col stride stays completely clear of sidebar.
    s.add_layer_surface(
        o,
        SurfaceId(900),
        LayerZ::Top,
        LayerAnchor {
            top: true,
            bottom: true,
            left: true,
            right: false,
        },
        (260.0, 0.0),
        [0.0; 4],
        260.0,
        KeyboardInteractivity::None,
    );

    // Spawn a1, a2 on (0, 0) -> opens (0, 1) +1 empty right AND (1, 0) +1 empty below.
    let a1 = open(&mut s, 10);
    let a2 = open(&mut s, 11);
    assert!(!s.active_viewport_is_empty());
    assert_eq!(s.workspace_grid(o).len(), 2);
    assert_eq!(s.workspace_grid(o)[0].len(), 2);
    assert_eq!(s.workspace_grid(o)[1].len(), 1);
    let right_empty = s.workspace_grid(o)[0][1];
    assert!(s.workspaces[&right_empty].is_empty());

    // Moving right past rightmost column `a2` steps onto (0, 1) +1 empty viewport!
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.active_workspace(), Some(right_empty));
    assert_eq!(s.focused_window(), None);
    assert!(s.active_viewport_is_empty());
    assert_eq!(s.active_grid_pos(o), Some((0, 1)));
    // Camera anchor for (0, 1) clears (0, 0)'s right edge + workspace_x_spacing even with sidebar.
    let anchor1 = s.active_output_anchor(o).unwrap();
    assert!(
        anchor1.x >= OUT.0 + s.workspace_x_spacing - 1e-3,
        "anchor1={anchor1:?} should clear output width + x_spacing"
    );
    // Moving right again is a clean no-op (never accumulates duplicate empty viewports).
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.active_workspace(), Some(right_empty));
    assert_eq!(s.workspace_grid(o)[0].len(), 2);

    // Moving left returns smoothly onto `a2` (rightmost column of (0, 0)), then `a1`.
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.active_workspace(), Some(w0));
    assert_eq!(s.focused_window(), Some(a2));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(a1));

    // Step right across a2 -> (0, 1) and spawn b1, b2: fills 100% -> 50/50 and opens (0, 2) +1!
    s.dispatch(WmAction::FocusDir(Direction::Right));
    s.dispatch(WmAction::FocusDir(Direction::Right));
    let b1 = open(&mut s, 20);
    assert!(!s.active_viewport_is_empty());
    close(s.windows[&b1].bounds.width, 720.0); // 100% of 1000 - 260 - 2*10
    assert_eq!(s.workspace_grid(o)[0].len(), 3, "opened (0, 2) +1 empty");

    // Step right onto (0, 2) and spawn c1 -> row 0 is now [w0, right_empty(b1), w2(c1), w3(+1)].
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.active_grid_pos(o), Some((0, 2)));
    let w2 = s.active_workspace().unwrap();
    let c1 = open(&mut s, 30);
    assert_eq!(s.workspace_grid(o)[0].len(), 4);

    // Continuous left traversal walks c1 -> b1 -> a2 -> a1 cleanly across all 3 viewports!
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(b1));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(a2));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(a1));

    // Closing the sole window `b1` on inactive intermediate viewport collapses it immediately!
    s.dispatch(WmAction::CloseWindow(b1));
    assert_eq!(s.workspace_grid(o)[0].len(), 3);
    assert_eq!(s.workspace_grid(o)[0][0], w0);
    assert_eq!(s.workspace_grid(o)[0][1], w2);
    assert_eq!(s.grid_pos(w2), Some((0, 1)));
    assert!(!s.workspaces.contains_key(&right_empty));

    // Closing active viewport `w2`'s sole window `c1` and leaving collapses `w2` cleanly too!
    s.dispatch(WmAction::FocusWindow(c1));
    s.dispatch(WmAction::CloseFocused);
    assert!(s.active_viewport_is_empty());
    // Because w2 was the last populated viewport in row 0, no duplicate +1 trails it.
    assert_eq!(s.workspace_grid(o)[0], vec![w0, w2]);
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.active_workspace(), Some(w0));
    assert_eq!(s.workspace_grid(o)[0].len(), 2);
}

#[test]
fn pivot_window_action_full_cycle_cross_viewport_and_no_churn() {
    let (mut s, o, w0) = wm(); // 1000 x 600, gap=10, pad=10 -> work_w = 980
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    assert_eq!(s.focused_window(), Some(b));

    // Mod+[: [A | B] -> [A / B] (100% width, B below A)
    s.dispatch(WmAction::PivotWindow { dir: Side::Left });
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![a, b]);
    close(s.windows[&a].bounds.width, 980.0);
    close(s.windows[&b].bounds.width, 980.0);
    assert!(s.windows[&b].local_rect.y > s.windows[&a].local_rect.y);

    // Mod+[: [A / B] -> [B | A] (50/50, B on left)
    s.dispatch(WmAction::PivotWindow { dir: Side::Left });
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![b, a]);
    close(s.windows[&b].bounds.width, 485.0);
    close(s.windows[&a].bounds.width, 485.0);
    assert!(s.windows[&b].local_rect.x < s.windows[&a].local_rect.x);

    // Mod+[: alone in col 0 of [B | A] at (0, 0) prepends a new left viewport at (0, 0) for B
    // (pushing A to (0, 1)) and emits WorldOriginShift; repeating Mod+[ on sole window B in
    // unnamed (0, 0) is a clean anti-churn no-op; Mod+] brings B right back into [B | A] on w0!
    s.drain_effects();
    s.dispatch(WmAction::PivotWindow { dir: Side::Left });
    let w_left = s.active_workspace().unwrap();
    assert_ne!(w_left, w0);
    assert_eq!(s.active_grid_pos(o), Some((0, 0)));
    assert_eq!(s.grid_pos(w0), Some((0, 1)));
    assert_eq!(ws_of(&s, b), w_left);
    assert_eq!(ws_of(&s, a), w0);
    close(s.windows[&b].bounds.width, 980.0);
    close(s.windows[&a].bounds.width, 980.0);
    let fx_left = s.drain_effects();
    assert!(fx_left
        .iter()
        .any(|e| matches!(e, WmEffect::WorldOriginShift { output, delta } if *output == o && delta[0] > 0.0)));
    // Second Mod+[ while B is the lone window in unnamed (0, 0) -> anti-churn no-op!
    s.dispatch(WmAction::PivotWindow { dir: Side::Left });
    assert_eq!(s.active_workspace(), Some(w_left));
    assert_eq!(s.workspace_grid(o)[0].len(), 3);
    // Mod+] moves B back right into w0 at its left edge ([B | A], 50/50) and collapses w_left!
    s.dispatch(WmAction::PivotWindow { dir: Side::Right });
    assert_eq!(s.active_workspace(), Some(w0));
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![b, a]);
    close(s.windows[&b].bounds.width, 485.0);
    close(s.windows[&a].bounds.width, 485.0);

    // Mod+]: [B | A] -> [B / A] (100% width, B on top!)
    s.dispatch(WmAction::PivotWindow { dir: Side::Right });
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![b, a]);
    close(s.windows[&b].bounds.width, 980.0);
    assert!(s.windows[&b].local_rect.y < s.windows[&a].local_rect.y);

    // Mod+]: [B / A] -> [A | B] (50/50, B on right)
    s.dispatch(WmAction::PivotWindow { dir: Side::Right });
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![a, b]);
    close(s.windows[&a].bounds.width, 485.0);
    close(s.windows[&b].bounds.width, 485.0);

    // Mod+]: alone in rightmost col -> moves B into +1 empty viewport (0, 1) at 100%,
    // expands A in (0, 0) to 100%, and opens (0, 2) +1 empty!
    s.dispatch(WmAction::PivotWindow { dir: Side::Right });
    let w1 = s.active_workspace().unwrap();
    assert_ne!(w1, w0);
    assert_eq!(s.active_grid_pos(o), Some((0, 1)));
    assert_eq!(ws_of(&s, b), w1);
    assert_eq!(s.focused_window(), Some(b));
    close(s.windows[&b].bounds.width, 980.0);
    close(s.windows[&a].bounds.width, 980.0);
    assert_eq!(s.workspace_grid(o)[0].len(), 3);

    // Mod+] again while B is sole window of unnamed w1 facing trailing +1 -> clean no-op (no churn)!
    s.dispatch(WmAction::PivotWindow { dir: Side::Right });
    assert_eq!(s.active_workspace(), Some(w1));
    assert_eq!(s.workspace_grid(o)[0].len(), 3);

    // Mod+[ from w1 moves B back into (0, 0) at its right edge ([A | B], 50/50) and collapses w1!
    s.dispatch(WmAction::PivotWindow { dir: Side::Left });
    assert_eq!(s.active_workspace(), Some(w0));
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![a, b]);
    close(s.windows[&a].bounds.width, 485.0);
    close(s.windows[&b].bounds.width, 485.0);
    assert_eq!(s.workspace_grid(o)[0].len(), 2);
}

#[test]
fn coupled_seam_actions_hit_testing_floating_occlusion_and_equalize() {
    let (mut s, o, _w0) = wm(); // 1000 x 600, gap=10, pad=10
    s.add_layer_surface(
        o,
        SurfaceId(900),
        LayerZ::Top,
        LayerAnchor {
            top: true,
            bottom: true,
            left: true,
            right: false,
        },
        (200.0, 0.0),
        [0.0; 4],
        200.0,
        KeyboardInteractivity::None,
    );
    // working_area = (200, 0, 800, 600) -> work_w = 780, work_h = 580
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = s
        .open_window_split(
            WindowSpec::new(SurfaceId(12), "c", "term"),
            SplitPlacement::Horizontal,
        )
        .expect("horizontal split");

    let gutters = s.split_gutters(o);
    assert_eq!(gutters.len(), 2);
    // Vertical seam centered at x = 200 + 800 / 2 = 600.0.
    let v = s
        .hit_test_split_gutter(o, Vec2::new(600.0, 300.0))
        .expect("hit vertical seam");
    assert_eq!(v.orientation, GutterOrientation::Vertical);
    assert_eq!(v.col, 0);
    assert_eq!(v.row, None);
    // Horizontal seam inside col 1 centered at y = 300.0, x in [605..990].
    let h = s
        .hit_test_split_gutter(o, Vec2::new(800.0, 300.0))
        .expect("hit horizontal seam");
    assert_eq!(h.orientation, GutterOrientation::Horizontal);
    assert_eq!(h.col, 1);
    assert_eq!(h.row, Some(0));
    // Point inside pane `a` misses all gutters.
    assert_eq!(s.hit_test_split_gutter(o, Vec2::new(350.0, 300.0)), None);

    // Drag vertical seam +100px and horizontal seam +60px -> coupled sizes + ConfigureWindow.
    s.drain_effects();
    s.dispatch(WmAction::ResizeColumnSeam {
        left_col: 0,
        delta_px: 100.0,
    });
    s.dispatch(WmAction::ResizeStackSeam {
        col: 1,
        top_idx: 0,
        delta_px: 60.0,
    });
    let fx = s.drain_effects();
    assert!(configures(&fx).contains(&a));
    assert!(configures(&fx).contains(&b));
    assert!(configures(&fx).contains(&c));
    close(s.windows[&a].bounds.width, 385.0 + 100.0);
    close(s.windows[&b].bounds.width, 385.0 - 100.0);
    close(s.windows[&b].bounds.height, 285.0 + 60.0);
    close(s.windows[&c].bounds.height, 285.0 - 60.0);

    // Overview and fullscreen suppress all gutters cleanly.
    s.dispatch(WmAction::ToggleOverview);
    assert!(s.split_gutters(o).is_empty());
    s.dispatch(WmAction::ToggleOverview);
    assert_eq!(s.split_gutters(o).len(), 2);

    // Floating window sitting over the vertical seam occludes hit_test_split_gutter!
    let flt = open(&mut s, 13);
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 650.0,
        y: 200.0,
        width: 200.0,
        height: 200.0,
    });
    // Vertical seam is now at x = 700.0, which sits right inside floating window [650..850]!
    assert_eq!(s.hit_test_split_gutter(o, Vec2::new(700.0, 300.0)), None);
    // Above floating window (y = 50.0), the seam is still hittable.
    assert!(s.hit_test_split_gutter(o, Vec2::new(700.0, 50.0)).is_some());
    s.dispatch(WmAction::CloseWindow(flt));

    // EqualizeSplits restores exact 50/50 columns & stack heights!
    s.dispatch(WmAction::EqualizeSplits);
    close(s.windows[&a].bounds.width, 385.0);
    close(s.windows[&b].bounds.width, 385.0);
    close(s.windows[&b].bounds.height, 285.0);
    close(s.windows[&c].bounds.height, 285.0);

    // Keyboard ResizeFocusedCoupled adjusts the focused window's adjacent seams cleanly.
    s.dispatch(WmAction::FocusWindow(c));
    s.dispatch(WmAction::ResizeFocusedCoupled {
        dx_px: -50.0,
        dy_px: -40.0,
    });
    close(s.windows[&a].bounds.width, 335.0);
    close(s.windows[&b].bounds.width, 435.0);
    close(s.windows[&b].bounds.height, 245.0);
    close(s.windows[&c].bounds.height, 325.0);
}

#[test]
fn legacy_v1_json_without_grid_coords_restores_and_2d_grid_roundtrips() {
    // 1. Build a 2D growing grid: Row 0 = [(0,0): a, (0,1): b, +1], Row 1 = [(1,0): c, +1], Row 2 = [+1].
    let (mut src, o_src, _) = wm();
    let a = open(&mut src, 10);
    src.dispatch(WmAction::FocusDir(Direction::Right));
    let b = open(&mut src, 11);
    src.dispatch(WmAction::SwitchWorkspaceIndex(1));
    let c = open(&mut src, 12);
    assert_eq!(src.grid_pos(ws_of(&src, a)), Some((0, 0)));
    assert_eq!(src.grid_pos(ws_of(&src, b)), Some((0, 1)));
    assert_eq!(src.grid_pos(ws_of(&src, c)), Some((1, 0)));
    let _ = o_src;

    let json_2d = src.save_json().expect("save 2d json");
    let snap_2d = WmSnapshot::from_json(&json_2d).expect("parse 2d json");

    // Restore 2D grid snapshot -> exact (row, col) coordinates preserved!
    let (mut dst, o_dst, _) = wm();
    let la = open(&mut dst, 100);
    let lb = open(&mut dst, 101);
    let lc = open(&mut dst, 102);
    let mut remap = BTreeMap::new();
    remap.insert(a, la);
    remap.insert(b, lb);
    remap.insert(c, lc);
    assert!(dst.restore_snapshot(&snap_2d, &remap));
    assert_eq!(dst.grid_pos(ws_of(&dst, la)), Some((0, 0)));
    assert_eq!(dst.grid_pos(ws_of(&dst, lb)), Some((0, 1)));
    assert_eq!(dst.grid_pos(ws_of(&dst, lc)), Some((1, 0)));
    assert_eq!(dst.workspace_grid(o_dst).len(), 3);
    assert_eq!(dst.workspace_grid(o_dst)[0].len(), 3); // [la, lb, +1]
    assert_eq!(dst.workspace_grid(o_dst)[1].len(), 2); // [lc, +1]
    assert_eq!(dst.workspace_grid(o_dst)[2].len(), 1); // [+1]

    // 2. Strip grid_row/grid_col from JSON to simulate a pre-grid legacy state-*.json file!
    let mut legacy_val: serde_json::Value = serde_json::from_str(&json_2d).unwrap();
    for ws in legacy_val["workspaces"].as_array_mut().unwrap() {
        let obj = ws.as_object_mut().unwrap();
        obj.remove("grid_row");
        obj.remove("grid_col");
    }
    let legacy_snap = WmSnapshot::from_json(&legacy_val.to_string()).expect("parse legacy v1 json");
    assert!(legacy_snap
        .workspaces
        .iter()
        .all(|w| w.grid_row.is_none() && w.grid_col.is_none()));

    let (mut dst_legacy, o_leg, _) = wm();
    let ma = open(&mut dst_legacy, 200);
    let mb = open(&mut dst_legacy, 201);
    let mc = open(&mut dst_legacy, 202);
    let mut remap2 = BTreeMap::new();
    remap2.insert(a, ma);
    remap2.insert(b, mb);
    remap2.insert(c, mc);
    assert!(dst_legacy.restore_snapshot(&legacy_snap, &remap2));
    // Legacy vertical workspaces restore cleanly as stacked rows (0,0), (1,0), (2,0) + trailing (3,0)!
    assert_eq!(dst_legacy.grid_pos(ws_of(&dst_legacy, ma)), Some((0, 0)));
    assert_eq!(dst_legacy.grid_pos(ws_of(&dst_legacy, mb)), Some((1, 0)));
    assert_eq!(dst_legacy.grid_pos(ws_of(&dst_legacy, mc)), Some((2, 0)));
    assert_eq!(dst_legacy.workspace_grid(o_leg).len(), 4);
}

#[test]
fn move_dir_horizontal_across_viewports_and_vertical_grid_col_preservation() {
    let (mut s, o, w0) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);

    // MoveDir(Right) at right edge carries `b` into (0, 1) at 100%, expanding `a` to 100%.
    s.dispatch(WmAction::MoveDir(Direction::Right));
    let w01 = ws_of(&s, b);
    assert_ne!(w01, w0);
    assert_eq!(s.grid_pos(w01), Some((0, 1)));
    close(s.windows[&a].bounds.width, 980.0);
    close(s.windows[&b].bounds.width, 980.0);

    // Move down from (0, 1) onto row 1 (which only has col 0 -> clamps to (1, 0)) and open `c` on (1, 0),
    // then step right to (1, 1) and open `d` so both row 0 and row 1 have >=2 columns!
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.active_grid_pos(o), Some((1, 0)));
    let c = open(&mut s, 12);
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.active_grid_pos(o), Some((1, 1)));
    let d = open(&mut s, 13);

    // FocusDir(Up) from (1, 1) lands directly on (0, 1) (preserving column 1)!
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(s.active_grid_pos(o), Some((0, 1)));
    assert_eq!(s.focused_window(), Some(b));

    // FocusDir(Down) from (0, 1) returns directly to (1, 1)!
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.active_grid_pos(o), Some((1, 1)));
    assert_eq!(s.focused_window(), Some(d));

    // FocusDir(Down) from (1, 1) to row 2 (single trailing empty cell) clamps cleanly to (2, 0).
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.active_grid_pos(o), Some((2, 0)));
    assert!(s.active_viewport_is_empty());

    // MoveDir(Left) brings `b` from (0, 1) back into (0, 0) at its right edge ([a | b], 50/50).
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::MoveDir(Direction::Left));
    assert_eq!(ws_of(&s, b), w0);
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![a, b]);
    close(s.windows[&a].bounds.width, 485.0);
    close(s.windows[&b].bounds.width, 485.0);

    // NaN / out-of-bounds seam resizes are safe no-ops.
    s.dispatch(WmAction::ResizeColumnSeam {
        left_col: 99,
        delta_px: 50.0,
    });
    s.dispatch(WmAction::ResizeColumnSeam {
        left_col: 0,
        delta_px: f32::NAN,
    });
    s.dispatch(WmAction::ResizeStackSeam {
        col: 99,
        top_idx: 0,
        delta_px: 20.0,
    });
    s.dispatch(WmAction::ResizeStackSeam {
        col: 0,
        top_idx: 0,
        delta_px: f32::INFINITY,
    });
    close(s.windows[&a].bounds.width, 485.0);
    close(s.windows[&b].bounds.width, 485.0);
    let _ = c;
}

/// Verify that NO two visible non-floating windows on `output` overlap anywhere in 2D world XY
/// (both within the same workspace and across adjacent 2D grid columns/rows), and that every
/// grid column `c + 1` clears grid column `c`'s rightmost window by at least `workspace_x_spacing`.
fn assert_no_visible_window_overlaps(s: &WmState, output: OutputId, label: &str) {
    struct WorldBox {
        id: WindowId,
        ws: WorkspaceId,
        row: usize,
        col: usize,
        x0: f32,
        x1: f32,
        y0: f32,
        y1: f32,
    }
    let out = &s.outputs[&output];
    let mut boxes: Vec<WorldBox> = Vec::new();
    for &ws_id in &out.workspaces {
        let ws = &s.workspaces[&ws_id];
        for wid in ws.layout.windows() {
            let win = &s.windows[&wid];
            if !win.visible {
                continue;
            }
            let x0 = win.pose.translation.x;
            let y_top = win.pose.translation.y;
            let x1 = x0 + win.bounds.width;
            let y_bot = y_top - win.bounds.height;
            assert!(
                [x0, x1, y_top, y_bot].iter().all(|v| v.is_finite()),
                "{label}: non-finite world AABB for {wid:?}"
            );
            boxes.push(WorldBox {
                id: wid,
                ws: ws_id,
                row: ws.grid_row,
                col: ws.grid_col,
                x0,
                x1,
                y0: y_bot,
                y1: y_top,
            });
        }
    }
    const EPS: f32 = 1e-2;
    for i in 0..boxes.len() {
        for j in (i + 1)..boxes.len() {
            let a = &boxes[i];
            let b = &boxes[j];
            let overlap_x = a.x0 < b.x1 - EPS && b.x0 < a.x1 - EPS;
            let overlap_y = a.y0 < b.y1 - EPS && b.y0 < a.y1 - EPS;
            assert!(
                !(overlap_x && overlap_y),
                "{label}: visible windows {:?} (ws {:?} @ ({},{}) x=[{:.1}..{:.1}] y=[{:.1}..{:.1}]) \
                 and {:?} (ws {:?} @ ({},{}) x=[{:.1}..{:.1}] y=[{:.1}..{:.1}]) OVERLAP!",
                a.id, a.ws, a.row, a.col, a.x0, a.x1, a.y0, a.y1,
                b.id, b.ws, b.row, b.col, b.x0, b.x1, b.y0, b.y1,
            );
            if a.row == b.row && b.col == a.col + 1 {
                assert!(
                    b.x0 >= a.x1 + s.workspace_x_spacing - EPS,
                    "{label}: col {} window {:?} (x0={:.1}) too close to col {} window {:?} (x1={:.1}, spacing={})",
                    b.col, b.id, b.x0, a.col, a.id, a.x1, s.workspace_x_spacing
                );
            }
        }
    }
}

#[test]
fn mod_shift_right_and_pivot_zero_overlap_matrix_sidebar_open_and_closed() {
    for nav_mode in [NavigationMode::CameraPan, NavigationMode::RowSlide] {
        for dock_w in [0.0f32, 383.0f32] {
            let tag = format!("nav={nav_mode:?} dock={dock_w}");
            let mut s = WmState::new();
            s.navigation_mode = nav_mode;
            let (o, w0) = s.add_output("main", (1920.0, 1022.0), 1.0);
            let dock_layer = (dock_w > 0.0).then(|| {
                s.add_layer_surface(
                    o,
                    SurfaceId(900),
                    LayerZ::Top,
                    LayerAnchor {
                        top: true,
                        bottom: true,
                        left: true,
                        right: false,
                    },
                    (dock_w, 0.0),
                    [0.0; 4],
                    dock_w,
                    KeyboardInteractivity::None,
                )
                .unwrap()
            });

            // 1. Two panes [a | b] -> Mod+Shift+Right moves b into (0, 1) at 100%, zero overlap.
            let a = open(&mut s, 10);
            let b = open(&mut s, 11);
            s.dispatch(WmAction::MoveDir(Direction::Right));
            assert_eq!(s.active_grid_pos(o), Some((0, 1)), "{tag}");
            assert_no_visible_window_overlaps(&s, o, &format!("{tag} 2-pane move right"));

            // 2. Move b back left, add c, toggle full-width on a (making (0, 0) overflow > 1920!),
            // then Mod+Shift+Right moves c into (0, 1) -> ZERO OVERLAP despite overflowed (0, 0)!
            s.dispatch(WmAction::MoveDir(Direction::Left));
            let c = open(&mut s, 12);
            s.dispatch(WmAction::FocusWindow(a));
            s.dispatch(WmAction::ToggleFullWidth);
            s.dispatch(WmAction::FocusWindow(c));
            settle(&mut s);
            assert_no_visible_window_overlaps(&s, o, &format!("{tag} full-width pre-move"));
            s.dispatch(WmAction::MoveDir(Direction::Right));
            assert_eq!(s.active_grid_pos(o), Some((0, 1)), "{tag}");
            assert_no_visible_window_overlaps(
                &s,
                o,
                &format!("{tag} full-width overflow move right"),
            );

            // Un-maximizing a on (0, 0) reflows [a, b] back to 50/50 and keeps zero overlap.
            s.dispatch(WmAction::FocusWindow(a));
            s.dispatch(WmAction::ToggleFullWidth);
            assert_no_visible_window_overlaps(&s, o, &format!("{tag} un-maximize reflow"));

            // 3. Stacked panes [a | (b / d)] -> Mod+Shift+Right on d moves only d to (0, 1).
            s.dispatch(WmAction::FocusWindow(b));
            let d = s
                .open_window_split(
                    WindowSpec::new(SurfaceId(13), "d", "term"),
                    SplitPlacement::Horizontal,
                )
                .unwrap();
            s.dispatch(WmAction::MoveDir(Direction::Right));
            assert_eq!(s.grid_pos(ws_of(&s, d)), Some((0, 1)), "{tag}");
            assert_eq!(ws_of(&s, b), w0, "{tag}");
            assert_no_visible_window_overlaps(&s, o, &format!("{tag} stacked pane move right"));

            // 4. Custom coupled resize + PivotWindow(Right) across viewport -> zero overlap.
            s.dispatch(WmAction::FocusWindow(b));
            s.dispatch(WmAction::ResizeColumnSeam {
                left_col: 0,
                delta_px: 200.0,
            });
            s.dispatch(WmAction::PivotWindow { dir: Side::Right });
            assert_eq!(s.grid_pos(ws_of(&s, b)), Some((0, 1)), "{tag}");
            assert_no_visible_window_overlaps(&s, o, &format!("{tag} custom-resize pivot right"));

            // 5. CycleWidthPreset overflow + 7-column MIN_SPLIT_COL_PX overflow -> Mod+Shift+Right.
            s.dispatch(WmAction::FocusWindow(a));
            let mut extra = Vec::new();
            for n in 20..26 {
                extra.push(open(&mut s, n));
            }
            s.dispatch(WmAction::CycleWidthPreset { forward: true });
            s.dispatch(WmAction::FocusLast);
            settle(&mut s);
            s.dispatch(WmAction::MoveDir(Direction::Right));
            assert_no_visible_window_overlaps(&s, o, &format!("{tag} 7-col overflow move right"));

            // 6. Toggle sidebar open <-> closed across populated 2D grid: zero stale origin/overlap!
            if let Some(layer_id) = dock_layer {
                s.dispatch(WmAction::SetLayerVisible {
                    id: layer_id,
                    visible: false,
                });
                assert_no_visible_window_overlaps(&s, o, &format!("{tag} sidebar closed"));
                s.dispatch(WmAction::SetLayerVisible {
                    id: layer_id,
                    visible: true,
                });
                assert_no_visible_window_overlaps(&s, o, &format!("{tag} sidebar reopened"));
            }
            let _ = (c, extra);
        }
    }
}

#[test]
fn restored_legacy_wide_strip_move_right_has_zero_overlap_and_clamps_view_offset() {
    // Simulate a real upgraded Stage session whose legacy state-*.json restored 4 half-width
    // columns (200% = 3840px wide on a 1920x1022 output, no grid_row/grid_col fields).
    let mut legacy_strip = StripLayout::new();
    for i in 1..=4 {
        legacy_strip.add_column(
            WindowId(i),
            crate::ColumnWidth::Proportion(0.5),
            Some(legacy_strip.columns.len()),
            true,
        );
    }
    let snap = WmSnapshot {
        version: STORE_VERSION,
        projection: CameraProjection::Ortho,
        focused_window: Some(WindowId(4)),
        outputs: vec![OutputSnapshot {
            id: OutputId(1),
            name: "main".to_owned(),
            logical_size: (1920.0, 1022.0),
            scale_factor: 1.0,
            active_workspace: WorkspaceId(2),
            workspaces: vec![WorkspaceId(2)],
            overview: false,
            working_area: Rect2D::new(0.0, 0.0, 1920.0, 1022.0),
        }],
        workspaces: vec![WorkspaceSnapshot {
            id: WorkspaceId(2),
            name: "1".to_owned(),
            output: OutputId(1),
            layout_mode: crate::LayoutMode::Strip,
            view_offset: 1920.0,
            fullscreen_window: None,
            windows: vec![WindowId(1), WindowId(2), WindowId(3), WindowId(4)],
            floating: vec![],
            tags: BTreeMap::new(),
            named: false,
            grid_row: None,
            grid_col: None,
            layout_state: legacy_strip.save_state(),
        }],
        windows: vec![],
    };

    let mut s = WmState::new();
    let (o, _) = s.add_output("main", (1920.0, 1022.0), 1.0);
    let mut remap = BTreeMap::new();
    let mut live = Vec::new();
    for i in 1..=4 {
        let w = open(&mut s, 100 + i);
        remap.insert(WindowId(i), w);
        live.push(w);
    }
    assert!(s.restore_snapshot(&snap, &remap));
    let w0 = s.active_workspace().unwrap();
    assert_no_visible_window_overlaps(&s, o, "legacy 4x50% restored");

    // Mod+Shift+Right on col 3 (live[3]): full-sizes in (0, 1) while (0, 0) still holds 3x50%
    // (2880px wide!). Must NOT overlap col 2 (live[2]) and must clamp (0, 0)'s view_offset!
    s.dispatch(WmAction::FocusWindow(live[3]));
    settle(&mut s);
    s.dispatch(WmAction::MoveDir(Direction::Right));
    let w1 = ws_of(&s, live[3]);
    assert_ne!(w1, w0);
    assert_eq!(s.grid_pos(w1), Some((0, 1)));
    close(s.windows[&live[3]].bounds.width, 1920.0 - 2.0 * s.pad);
    assert_no_visible_window_overlaps(&s, o, "legacy 3x50% left + full-sized right");

    let max_w0_after_1 = s.workspaces[&w0].layout.max_view_offset(s.layout_input(o));
    assert!(
        s.workspaces[&w0].view_offset <= max_w0_after_1 + 1e-2
            && s.workspaces[&w0].target_view_offset <= max_w0_after_1 + 1e-2,
        "stale view_offset on (0,0): vo={} target={} max={}",
        s.workspaces[&w0].view_offset,
        s.workspaces[&w0].target_view_offset,
        max_w0_after_1
    );

    // Move live[2] right too: (0, 0) drops to 2x50% (fits 100% of 1920px), so its view_offset
    // MUST snap/clamp cleanly to 0.0 (zero stale overhang!).
    s.dispatch(WmAction::FocusWindow(live[2]));
    settle(&mut s);
    s.dispatch(WmAction::MoveDir(Direction::Right));
    close(s.workspaces[&w0].view_offset, 0.0);
    close(s.workspaces[&w0].target_view_offset, 0.0);
    assert_no_visible_window_overlaps(&s, o, "legacy 2x50% left + 2x50% right");

    // Stepping back left onto (0, 0) focuses rightmost col live[1] and updates view target cleanly.
    s.dispatch(WmAction::FocusFirst);
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.active_workspace(), Some(w0));
    assert_eq!(s.focused_window(), Some(live[1]));
    close(s.workspaces[&w0].target_view_offset, 0.0);
}

#[test]
fn drag_hint_world_on_empty_grid_viewport_stays_strictly_inside_target_viewport() {
    let (mut s, o, w0) = wm();
    let _a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let right_empty = s.workspace_grid(o)[0][1];
    let hint = s
        .drag_hint_world(b, right_empty, Vec2::new(100.0, 100.0))
        .expect("empty viewport drag hint");
    let wa = s.working_area(o);
    let right_origin = s.workspaces[&right_empty].world_origin;
    let left_max_x = s.windows[&b].pose.translation.x + s.windows[&b].bounds.width;
    assert!(
        hint.x >= right_origin.x + s.pad - 1e-3 && hint.x > left_max_x + s.workspace_x_spacing - 1.0,
        "empty viewport hint {hint:?} bled left into {w0:?} (right_origin={right_origin:?}, left_max_x={left_max_x})"
    );
    close(hint.width, wa.width - 2.0 * s.pad);
    close(hint.height, wa.height - 2.0 * s.pad);
}

#[test]
fn row_stride_prevents_fullscreen_vertical_overlap_with_top_and_bottom_bars() {
    let (mut s, o, _w0) = wm();
    // Large top + bottom bars (160px > workspace_y_spacing=120) so fullscreen window (600px tall)
    // would overlap row 1 if row_stride only used working_area.height (440px).
    s.add_layer_surface(
        o,
        SurfaceId(900),
        LayerZ::Top,
        LayerAnchor::TOP_BAR,
        (0.0, 80.0),
        [0.0; 4],
        80.0,
        KeyboardInteractivity::None,
    );
    s.add_layer_surface(
        o,
        SurfaceId(901),
        LayerZ::Top,
        LayerAnchor {
            top: false,
            bottom: true,
            left: true,
            right: true,
        },
        (0.0, 80.0),
        [0.0; 4],
        80.0,
        KeyboardInteractivity::None,
    );
    let a = open(&mut s, 10);
    s.dispatch(WmAction::ToggleFullscreen);
    s.dispatch(WmAction::SwitchWorkspaceIndex(1));
    let _b = open(&mut s, 11);
    s.dispatch(WmAction::FocusWindow(a));
    assert_no_visible_window_overlaps(&s, o, "fullscreen + top/bottom bars across rows");
}

#[test]
fn overview_and_3d_pin_layout_area_so_sidebar_toggle_and_drag_emit_zero_configures() {
    let mut s = WmState::new();
    let (o, _w0) = s.add_output("main", (1920.0, 1022.0), 1.0);
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    assert_eq!(s.outputs[&o].pinned_layout_insets, None);
    assert_eq!(s.layout_area(o), s.working_area(o));
    assert_eq!(s.layout_area(o), Rect2D::new(0.0, 0.0, 1920.0, 1022.0));

    let pose_a0 = s.windows[&a].pose;
    let bounds_a0 = s.windows[&a].bounds;
    let pose_b0 = s.windows[&b].pose;
    let bounds_b0 = s.windows[&b].bounds;
    let anchor0 = s.active_output_anchor(o).unwrap();
    s.drain_effects();

    // 1. Enter Overview (Mod+O): pins live insets [0, 0, 0, 0] with zero ConfigureWindow.
    s.dispatch(WmAction::ToggleOverview);
    assert!(s.outputs[&o].overview);
    assert_eq!(
        s.outputs[&o].pinned_layout_insets,
        Some([0.0, 0.0, 0.0, 0.0])
    );
    assert!(configures(&s.drain_effects()).is_empty());

    // Add 383px sidebar while in Overview: WorkingAreaChanged + Damage fire, ZERO ConfigureWindow,
    // and every window's pose, bounds, and active_output_anchor stay bit-for-bit identical!
    let sidebar1 = s
        .add_layer_surface(
            o,
            SurfaceId(900),
            LayerZ::Top,
            LayerAnchor {
                top: true,
                bottom: true,
                left: true,
                right: false,
            },
            (383.0, 0.0),
            [0.0; 4],
            383.0,
            KeyboardInteractivity::None,
        )
        .unwrap();
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::WorkingAreaChanged {
        output: o,
        working_area: Rect2D::new(383.0, 0.0, 1537.0, 1022.0),
    }));
    assert!(fx.contains(&WmEffect::Damage { output: o }));
    assert!(
        configures(&fx).is_empty(),
        "must not reconfigure in Overview"
    );
    assert_eq!(s.working_area(o), Rect2D::new(383.0, 0.0, 1537.0, 1022.0));
    assert_eq!(s.layout_area(o), Rect2D::new(0.0, 0.0, 1920.0, 1022.0));
    assert_eq!(s.windows[&a].pose, pose_a0);
    assert_eq!(s.windows[&a].bounds, bounds_a0);
    assert_eq!(s.windows[&b].pose, pose_b0);
    assert_eq!(s.windows[&b].bounds, bounds_b0);
    assert_eq!(s.active_output_anchor(o).unwrap(), anchor0);

    // Simulate dragging sidebar width to 280px (remove + re-add) in Overview: still zero configures!
    s.dispatch(WmAction::RemoveLayerSurface(sidebar1));
    let sidebar2 = s
        .add_layer_surface(
            o,
            SurfaceId(901),
            LayerZ::Top,
            LayerAnchor {
                top: true,
                bottom: true,
                left: true,
                right: false,
            },
            (280.0, 0.0),
            [0.0; 4],
            280.0,
            KeyboardInteractivity::None,
        )
        .unwrap();
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::WorkingAreaChanged {
        output: o,
        working_area: Rect2D::new(280.0, 0.0, 1640.0, 1022.0),
    }));
    assert!(configures(&fx).is_empty());
    assert_eq!(s.windows[&a].pose, pose_a0);
    assert_eq!(s.windows[&a].bounds, bounds_a0);
    assert_eq!(s.windows[&b].pose, pose_b0);
    assert_eq!(s.windows[&b].bounds, bounds_b0);

    // 2. Switch Overview -> Fit-All -> 3D Perspective -> exit Overview (staying in 3D):
    // frozen insets stay preserved throughout without returning to 2D!
    s.dispatch(WmAction::ToggleFitAllOverview);
    s.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    s.dispatch(WmAction::ToggleFitAllOverview);
    assert!(!s.outputs[&o].overview);
    assert_eq!(s.projection, CameraProjection::Perspective);
    assert_eq!(
        s.outputs[&o].pinned_layout_insets,
        Some([0.0, 0.0, 0.0, 0.0])
    );
    assert!(configures(&s.drain_effects()).is_empty());

    // Toggle sidebar hidden then visible again in 3D Perspective: still ZERO configures!
    s.dispatch(WmAction::SetLayerVisible {
        id: sidebar2,
        visible: false,
    });
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::WorkingAreaChanged {
        output: o,
        working_area: Rect2D::new(0.0, 0.0, 1920.0, 1022.0),
    }));
    assert!(configures(&fx).is_empty());
    s.dispatch(WmAction::SetLayerVisible {
        id: sidebar2,
        visible: true,
    });
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::WorkingAreaChanged {
        output: o,
        working_area: Rect2D::new(280.0, 0.0, 1640.0, 1022.0),
    }));
    assert!(configures(&fx).is_empty());
    assert_eq!(s.windows[&a].pose, pose_a0);
    assert_eq!(s.windows[&a].bounds, bounds_a0);
    assert_eq!(s.windows[&b].pose, pose_b0);
    assert_eq!(s.windows[&b].bounds, bounds_b0);

    // 3. Return to normal 2D Ortho with 280px sidebar still open: clears pin and reconciles!
    s.dispatch(WmAction::SetProjection(CameraProjection::Ortho));
    let fx = s.drain_effects();
    assert_eq!(s.outputs[&o].pinned_layout_insets, None);
    assert_eq!(s.layout_area(o), Rect2D::new(280.0, 0.0, 1640.0, 1022.0));
    let cfgs = configures(&fx);
    assert!(cfgs.contains(&a) && cfgs.contains(&b));
    let expected_half = ((1640.0 - 2.0 * s.pad) + s.gap) * 0.5 - s.gap;
    close(s.windows[&a].bounds.width, expected_half);
    close(s.windows[&b].bounds.width, expected_half);
    close(s.windows[&a].pose.translation.x, 280.0 + s.pad);

    // 4. Reverse case: enter Overview with sidebar OPEN (280px), close sidebar in Overview
    // (stays pinned at 280px, zero configures), then exit Overview -> immediately expands to 1920!
    s.dispatch(WmAction::ToggleOverview);
    assert_eq!(
        s.outputs[&o].pinned_layout_insets,
        Some([280.0, 0.0, 0.0, 0.0])
    );
    s.drain_effects();
    s.dispatch(WmAction::SetLayerVisible {
        id: sidebar2,
        visible: false,
    });
    let fx = s.drain_effects();
    assert!(configures(&fx).is_empty());
    assert_eq!(s.layout_area(o), Rect2D::new(280.0, 0.0, 1640.0, 1022.0));
    s.dispatch(WmAction::ToggleOverview);
    let fx = s.drain_effects();
    assert_eq!(s.outputs[&o].pinned_layout_insets, None);
    assert_eq!(s.layout_area(o), Rect2D::new(0.0, 0.0, 1920.0, 1022.0));
    let cfgs = configures(&fx);
    assert!(cfgs.contains(&a) && cfgs.contains(&b));
    assert_eq!(s.windows[&a].bounds, bounds_a0);
    assert_eq!(s.windows[&b].bounds, bounds_b0);
}

#[test]
fn pinned_layout_area_scales_cleanly_on_resize_output_including_extreme_shrink() {
    let mut s = WmState::new();
    let (o, _w0) = s.add_output("main", (1920.0, 1022.0), 1.0);
    let a = open(&mut s, 10);
    let sidebar = s
        .add_layer_surface(
            o,
            SurfaceId(900),
            LayerZ::Top,
            LayerAnchor {
                top: true,
                bottom: true,
                left: true,
                right: false,
            },
            (383.0, 0.0),
            [0.0; 4],
            383.0,
            KeyboardInteractivity::None,
        )
        .unwrap();

    // Enter 3D Perspective (pins left=383), then hide sidebar.
    s.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    s.dispatch(WmAction::SetLayerVisible {
        id: sidebar,
        visible: false,
    });
    assert_eq!(s.working_area(o), Rect2D::new(0.0, 0.0, 1920.0, 1022.0));
    assert_eq!(s.layout_area(o), Rect2D::new(383.0, 0.0, 1537.0, 1022.0));

    // Host window resizes to 1600x900: layout_area scales cleanly keeping pinned left=383.
    s.dispatch(WmAction::ResizeOutput {
        output: o,
        logical_size: (1600.0, 900.0),
        scale_factor: 1.0,
    });
    assert_eq!(s.working_area(o), Rect2D::new(0.0, 0.0, 1600.0, 900.0));
    assert_eq!(s.layout_area(o), Rect2D::new(383.0, 0.0, 1217.0, 900.0));
    close(s.windows[&a].bounds.width, 1217.0 - 2.0 * s.pad);

    // Extreme shrink smaller than pinned inset (300 < 383): stays finite and >= 1.0!
    s.dispatch(WmAction::ResizeOutput {
        output: o,
        logical_size: (300.0, 200.0),
        scale_factor: 1.0,
    });
    let la = s.layout_area(o);
    assert!(la.width >= 1.0 && la.height >= 1.0 && la.x.is_finite() && la.y.is_finite());

    // Return to normal 2D Ortho: reconciles to live working_area (300x200).
    s.dispatch(WmAction::SetProjection(CameraProjection::Ortho));
    assert_eq!(s.outputs[&o].pinned_layout_insets, None);
    assert_eq!(s.layout_area(o), Rect2D::new(0.0, 0.0, 300.0, 200.0));
}

#[test]
fn restore_snapshot_syncs_pinned_layout_insets_for_restored_mode() {
    let (mut src, _o_src, _w0) = wm();
    let a = open(&mut src, 10);
    src.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    let snap_3d = src.snapshot();
    src.dispatch(WmAction::SetProjection(CameraProjection::Ortho));
    let snap_2d = src.snapshot();

    let (mut dst, o_dst, _) = wm();
    let la = open(&mut dst, 100);
    let mut remap = BTreeMap::new();
    remap.insert(a, la);

    assert!(dst.restore_snapshot(&snap_3d, &remap));
    assert!(dst.outputs[&o_dst].pinned_layout_insets.is_some());

    assert!(dst.restore_snapshot(&snap_2d, &remap));
    assert_eq!(dst.outputs[&o_dst].pinned_layout_insets, None);
}

#[test]
fn tiled_terminal_keeps_allocated_slot_frame_on_zoomed_constraints_while_floating_clamps() {
    let mut s = WmState::new();
    s.gap = 10.0;
    s.pad = 10.0;
    s.centering = Centering::Never;
    let (_o, _w) = s.add_output("narrow", (420.0, 600.0), 1.0);
    s.drain_effects();

    let mut spec_a = WindowSpec::new(SurfaceId(10), "term-a", "terminal");
    spec_a.constraints = SizeConstraints {
        min_width: 180.0,
        min_height: 120.0,
        step_x: Some(9.0),
        step_y: Some(20.0),
        ..SizeConstraints::default()
    };
    let mut spec_b = WindowSpec::new(SurfaceId(11), "term-b", "terminal");
    spec_b.constraints = spec_a.constraints;

    let a = s.open_window(spec_a).expect("open term-a");
    let b = s.open_window(spec_b).expect("open term-b");
    s.drain_effects();

    // Two side-by-side splits in 400px usable width -> 195px each (NOT truncated to 189px!).
    close(s.windows[&a].bounds.width, 195.0);
    close(s.windows[&b].bounds.width, 195.0);
    close(s.windows[&a].bounds.height, 580.0);

    // Zoom term-a to extreme 48px cell height (step_x=22, step_y=48, min_width=176):
    // frame stays exact 195x580 (neither shrinks to 176 nor clips/overflows right edge!).
    s.windows.get_mut(&a).unwrap().constraints = SizeConstraints {
        min_width: 176.0,
        min_height: 96.0,
        step_x: Some(22.0),
        step_y: Some(48.0),
        ..SizeConstraints::default()
    };
    s.relayout_all();
    close(s.windows[&a].bounds.width, 195.0);
    close(s.windows[&a].bounds.height, 580.0);

    // Even if a caller supplies an oversized min_width on a discrete-stepped tiled terminal,
    // tiled bounds still stay anchored to the allocated slot (195px) rather than overflowing.
    s.windows.get_mut(&a).unwrap().constraints.min_width = 440.0;
    s.relayout_all();
    close(s.windows[&a].bounds.width, 195.0);

    // Floating windows with discrete steps still clamp & snap to their SizeConstraints.
    s.windows.get_mut(&b).unwrap().constraints = SizeConstraints {
        min_width: 180.0,
        min_height: 120.0,
        step_x: Some(20.0),
        step_y: Some(20.0),
        ..SizeConstraints::default()
    };
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: b,
        x: 20.0,
        y: 20.0,
        width: 50.0,
        height: 40.0,
    });
    assert!(s.windows[&b].bounds.width >= 180.0);
    assert!(s.windows[&b].bounds.height >= 120.0);
    close(s.windows[&b].bounds.width % 20.0, 0.0);
    close(s.windows[&b].bounds.height % 20.0, 0.0);
}

#[test]
fn tiled_non_stepped_window_with_large_min_size_fits_narrow_and_short_splits() {
    let mut s = WmState::new();
    s.gap = 10.0;
    s.pad = 10.0;
    s.centering = Centering::Never;
    let (_o, _w) = s.add_output("laptop", (1000.0, 600.0), 2.0);
    s.drain_effects();

    // Non-stepped embedded app (like `machine-agents` with standalone min_size 740x520).
    let mut spec_app = WindowSpec::new(SurfaceId(10), "Agents", "machine-agents");
    spec_app.constraints = SizeConstraints {
        min_width: 740.0,
        min_height: 520.0,
        ..SizeConstraints::default()
    };
    let app = s.open_window(spec_app).expect("open app");
    let term = open(&mut s, 11);
    let effects = s.drain_effects();

    // Side-by-side split in 980px usable width -> 485px each (< 740px min_width):
    // tiled bounds and Configure must stay at the allocated 485x580 slot (zero clipping).
    close(s.windows[&app].bounds.width, 485.0);
    close(s.windows[&app].bounds.height, 580.0);
    let last_app_cfg = effects
        .iter()
        .rev()
        .find_map(|e| match e {
            WmEffect::ConfigureWindow {
                window, configure, ..
            } if *window == app => Some(*configure),
            _ => None,
        })
        .expect("app ConfigureWindow");
    close(last_app_cfg.width, 485.0);
    close(last_app_cfg.height, 580.0);

    // Move `term` stacked into the same column -> vertical split in 580px height -> 285px each
    // (< 520px min_height): tiled height must fit 285px without overflowing or clipping bottom UI.
    s.dispatch(WmAction::FocusWindow(term));
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    let v_effects = s.drain_effects();
    close(s.windows[&app].bounds.height, 285.0);
    let last_v_cfg = v_effects
        .iter()
        .rev()
        .find_map(|e| match e {
            WmEffect::ConfigureWindow {
                window, configure, ..
            } if *window == app => Some(*configure),
            _ => None,
        })
        .expect("app vertical split ConfigureWindow");
    close(last_v_cfg.height, 285.0);

    // Optional max_width/max_height caps still clamp tiled bounds when smaller than the slot.
    s.windows.get_mut(&app).unwrap().constraints.max_width = Some(300.0);
    s.windows.get_mut(&app).unwrap().constraints.max_height = Some(200.0);
    s.relayout_all();
    let max_effects = s.drain_effects();
    close(s.windows[&app].bounds.width, 300.0);
    close(s.windows[&app].bounds.height, 200.0);
    let last_max_cfg = max_effects
        .iter()
        .rev()
        .find_map(|e| match e {
            WmEffect::ConfigureWindow {
                window, configure, ..
            } if *window == app => Some(*configure),
            _ => None,
        })
        .expect("app max-capped ConfigureWindow");
    close(last_max_cfg.width, 300.0);
    close(last_max_cfg.height, 200.0);

    // Clear max caps before verifying floating still honors min_width/min_height.
    s.windows.get_mut(&app).unwrap().constraints.max_width = None;
    s.windows.get_mut(&app).unwrap().constraints.max_height = None;

    // Floating still honors the app's min_width/min_height constraints.
    s.dispatch(WmAction::FocusWindow(app));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: app,
        x: 20.0,
        y: 20.0,
        width: 300.0,
        height: 200.0,
    });
    assert!(s.windows[&app].bounds.width >= 740.0);
    assert!(s.windows[&app].bounds.height >= 520.0);
}

#[test]
fn layer_cache_tracks_layer_mutations_resize_and_direct_relayout() {
    let mut s = WmState::new();
    let (o, _) = s.add_output("DP-1", (1600.0, 1000.0), 1.0);
    assert_eq!(s.working_area(o), Rect2D::new(0.0, 0.0, 1600.0, 1000.0));
    assert_eq!(s.layers_for_output_cached(o).1.len(), 0);

    let dock = s
        .add_layer_surface(
            o,
            SurfaceId(100),
            LayerZ::Top,
            LayerAnchor::LEFT_RAIL,
            (240.0, 0.0),
            [0.0; 4],
            240.0,
            KeyboardInteractivity::None,
        )
        .unwrap();
    assert_eq!(s.working_area(o), Rect2D::new(240.0, 0.0, 1360.0, 1000.0));
    let (wa_cached, placed_cached) = s.layers_for_output_cached(o);
    let (wa_owned, placed_owned) = s.layers_for_output(o);
    assert_eq!(wa_cached, wa_owned);
    assert_eq!(placed_cached, placed_owned.as_slice());

    // Direct `wm.layers` mutation followed by `relayout_all()` refreshes cache cleanly.
    s.layers.get_mut(&dock).unwrap().exclusive_zone = 320.0;
    s.layers.get_mut(&dock).unwrap().size = (320.0, 0.0);
    s.relayout_all();
    assert_eq!(s.working_area(o), Rect2D::new(320.0, 0.0, 1280.0, 1000.0));
    assert_eq!(s.layers_for_output_cached(o).1[0].rect.width, 320.0);

    // Hide layer via action -> full working area restored.
    s.dispatch(WmAction::SetLayerVisible {
        id: dock,
        visible: false,
    });
    assert_eq!(s.working_area(o), Rect2D::new(0.0, 0.0, 1600.0, 1000.0));
    assert!(s.layers_for_output_cached(o).1.is_empty());

    // Re-show + output resize updates cache.
    s.dispatch(WmAction::SetLayerVisible {
        id: dock,
        visible: true,
    });
    s.dispatch(WmAction::ResizeOutput {
        output: o,
        logical_size: (1920.0, 1080.0),
        scale_factor: 1.0,
    });
    assert_eq!(s.working_area(o), Rect2D::new(320.0, 0.0, 1600.0, 1080.0));
    assert_eq!(s.layers_for_output_cached(o).1[0].rect.height, 1080.0);

    // Remove layer -> cache returns to empty.
    assert!(s.remove_layer_surface(dock));
    assert_eq!(s.working_area(o), Rect2D::new(0.0, 0.0, 1920.0, 1080.0));
    assert!(s.layers_for_output_cached(o).1.is_empty());
}

fn assert_configures_precede_focus_changed(
    fx: &[WmEffect],
    expected_focus: WindowId,
    label: &str,
) -> WindowConfigure {
    let focus_idx = fx
        .iter()
        .position(|e| {
            matches!(
                e,
                WmEffect::FocusChanged {
                    current: Some(w),
                    ..
                } if *w == expected_focus
            )
        })
        .unwrap_or_else(|| panic!("{label}: missing FocusChanged to {expected_focus:?} in {fx:?}"));
    let mut target_cfg = None;
    for (idx, e) in fx.iter().enumerate() {
        if let WmEffect::ConfigureWindow {
            window, configure, ..
        } = e
        {
            assert!(
                idx < focus_idx,
                "{label}: ConfigureWindow({window:?}) at idx {idx} must precede FocusChanged at idx {focus_idx}: {fx:?}"
            );
            if *window == expected_focus {
                target_cfg = Some(*configure);
            }
        }
    }
    let cfg = target_cfg.unwrap_or_else(|| {
        panic!("{label}: missing ConfigureWindow for {expected_focus:?} in {fx:?}")
    });
    assert!(
        cfg.flags.focused,
        "{label}: ConfigureWindow for {expected_focus:?} must already carry focused=true: {cfg:?}"
    );
    cfg
}

#[test]
fn configure_window_precedes_focus_changed_across_relayout_actions() {
    // 1. open_window_split (Vertical): opening `b` splits `a` and focuses `b`.
    let (mut s, o, w1) = wm();
    let a = open(&mut s, 10);
    s.drain_effects();
    let b = s
        .open_window_split(
            WindowSpec::new(SurfaceId(11), "w11", "test"),
            SplitPlacement::Vertical,
        )
        .unwrap();
    let fx = s.drain_effects();
    let cfg_b = assert_configures_precede_focus_changed(&fx, b, "open_window_split(Vertical)");
    close(cfg_b.width, 485.0);

    // 2. set_window_fullscreen on unfocused `a`: `a` resizes 485x580 -> 1000x600 and takes focus.
    s.set_window_fullscreen(a, true);
    let fx = s.drain_effects();
    let cfg_a = assert_configures_precede_focus_changed(&fx, a, "set_window_fullscreen(unfocused)");
    assert!(cfg_a.flags.fullscreen);
    close(cfg_a.width, OUT.0);
    close(cfg_a.height, OUT.1);

    // Exit fullscreen and verify FocusWindow on unfocused `b` also configures before focusing.
    s.set_window_fullscreen(a, false);
    s.drain_effects();
    s.dispatch(WmAction::FocusWindow(b));
    let fx = s.drain_effects();
    assert_configures_precede_focus_changed(&fx, b, "FocusWindow(unfocused)");

    // 3. drop_window on unfocused `a` onto `b`'s top stack (same workspace): resizes + focuses `a`.
    assert_eq!(s.focused_window(), Some(b));
    let b_rect = s.windows[&b].local_rect;
    s.dispatch(WmAction::DropWindow {
        window: a,
        workspace: w1,
        local_x: b_rect.x + b_rect.width * 0.5,
        local_y: b_rect.y + 5.0,
    });
    let fx = s.drain_effects();
    let cfg_drop = assert_configures_precede_focus_changed(&fx, a, "drop_window(same ws)");
    close(cfg_drop.width, 980.0);

    // 3b. drop_window of unfocused `b` onto a different workspace `w2`.
    let w2 = s.create_workspace(o, "two").unwrap();
    s.drain_effects();
    assert_eq!(s.focused_window(), Some(a));
    s.dispatch(WmAction::DropWindow {
        window: b,
        workspace: w2,
        local_x: 100.0,
        local_y: 100.0,
    });
    let fx = s.drain_effects();
    assert_configures_precede_focus_changed(&fx, b, "drop_window(cross ws)");
    let focus_events = fx
        .iter()
        .filter(|e| matches!(e, WmEffect::FocusChanged { .. }))
        .count();
    assert_eq!(
        focus_events, 1,
        "cross-workspace drop emits one FocusChanged"
    );

    // 4. switch_workspace back to `w1` (focuses `a`).
    s.dispatch(WmAction::SwitchWorkspace(w1));
    let fx = s.drain_effects();
    assert_configures_precede_focus_changed(&fx, a, "switch_workspace");

    // 5. close_window on focused `c` reflows remaining `a` (485 -> 980) and focuses `a`.
    let c = open(&mut s, 12);
    s.drain_effects();
    assert_eq!(s.focused_window(), Some(c));
    s.dispatch(WmAction::CloseWindow(c));
    let fx = s.drain_effects();
    let cfg_after_close = assert_configures_precede_focus_changed(&fx, a, "close_window");
    close(cfg_after_close.width, 980.0);

    // 6. raise_floating on unfocused floating window `flt`.
    let flt = open(&mut s, 13);
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::FocusWindow(a));
    s.drain_effects();
    s.dispatch(WmAction::RaiseFloating(flt));
    let fx = s.drain_effects();
    assert_configures_precede_focus_changed(&fx, flt, "raise_floating");

    // 7. FocusDir / FocusFirst / FocusLast emit ConfigureWindow before FocusChanged.
    s.dispatch(WmAction::FocusDir(Direction::Left));
    let fx = s.drain_effects();
    assert_configures_precede_focus_changed(&fx, a, "focus_dir(floating -> strip)");

    let d = open(&mut s, 14);
    s.drain_effects();
    assert_eq!(s.focused_window(), Some(d));
    s.dispatch(WmAction::FocusFirst);
    let fx = s.drain_effects();
    assert_configures_precede_focus_changed(&fx, a, "focus_first");
    s.dispatch(WmAction::FocusLast);
    let fx = s.drain_effects();
    assert_configures_precede_focus_changed(&fx, d, "focus_last");

    // 8. restore_snapshot emits ConfigureWindow before FocusChanged.
    let snap = s.snapshot();
    let mut dst = WmState::new();
    dst.gap = 10.0;
    dst.pad = 10.0;
    dst.centering = Centering::Never;
    let (_do, _dw) = dst.add_output("main", OUT, 1.0);
    let mut remap = BTreeMap::new();
    for (idx, w) in snap.windows.iter().enumerate() {
        let live = open(&mut dst, 100 + idx as u64);
        remap.insert(w.id, live);
    }
    dst.dispatch(WmAction::FocusWindow(remap[&a]));
    dst.drain_effects();
    assert!(dst.restore_snapshot(&snap, &remap));
    let fx = dst.drain_effects();
    assert_configures_precede_focus_changed(&fx, remap[&d], "restore_snapshot");
}

#[test]
fn split_seam_and_floating_drags_wire_resizing_flag_and_flush_on_end_or_cancel() {
    let (mut s, _o, _w1) = wm();
    // Build 3 columns: col 0 = [a, b] (stacked), col 1 = [c], col 2 = [d].
    let a = open(&mut s, 10);
    let b = s
        .open_window_split(
            WindowSpec::new(SurfaceId(11), "w11", "test"),
            SplitPlacement::Horizontal,
        )
        .unwrap();
    let c = s
        .open_window_split(
            WindowSpec::new(SurfaceId(12), "w12", "test"),
            SplitPlacement::Vertical,
        )
        .unwrap();
    let d = s
        .open_window_split(
            WindowSpec::new(SurfaceId(13), "w13", "test"),
            SplitPlacement::Vertical,
        )
        .unwrap();
    s.drain_effects();

    // Helper: extract (WindowId, WindowConfigure) pairs from effects.
    let cfg_pairs = |fx: &[WmEffect]| -> Vec<(WindowId, WindowConfigure)> {
        fx.iter()
            .filter_map(|e| match e {
                WmEffect::ConfigureWindow {
                    window, configure, ..
                } => Some((*window, *configure)),
                _ => None,
            })
            .collect()
    };

    // 1. Column seam drag between col 0 ([a, b]) and col 1 ([c]); col 2 ([d]) untouched.
    assert!(!s.has_active_resize_drag());
    s.dispatch(WmAction::BeginResizeColumnSeam { left_col: 0 });
    assert!(s.has_active_resize_drag());
    assert!(s.is_window_resizing(a));
    assert!(s.is_window_resizing(b));
    assert!(s.is_window_resizing(c));
    assert!(!s.is_window_resizing(d));
    let start_cfgs = cfg_pairs(&s.drain_effects());
    assert_eq!(start_cfgs.len(), 3);
    assert!(start_cfgs
        .iter()
        .all(|(w, cfg)| *w != d && cfg.flags.resizing));

    // Active drag motion emits resizing == true on a, b, c and nothing on d.
    s.dispatch(WmAction::ResizeColumnSeam {
        left_col: 0,
        delta_px: 40.0,
    });
    let drag_cfgs = cfg_pairs(&s.drain_effects());
    assert_eq!(drag_cfgs.len(), 3);
    assert!(drag_cfgs
        .iter()
        .all(|(w, cfg)| *w != d && cfg.flags.resizing));
    let final_w_a = s.windows[&a].bounds.width;
    let final_w_c = s.windows[&c].bounds.width;

    // Mouse-up with NO further bounds change emits resizing == false for a, b, c with final sizes.
    s.dispatch(WmAction::EndResizeDrag);
    assert!(!s.has_active_resize_drag());
    let end_cfgs = cfg_pairs(&s.drain_effects());
    assert_eq!(end_cfgs.len(), 3);
    assert!(end_cfgs
        .iter()
        .all(|(w, cfg)| *w != d && !cfg.flags.resizing));
    let end_a = end_cfgs.iter().find(|(w, _)| *w == a).unwrap().1;
    let end_c = end_cfgs.iter().find(|(w, _)| *w == c).unwrap().1;
    close(end_a.width, final_w_a);
    close(end_c.width, final_w_c);

    // Redundant EndResizeDrag is a clean no-op (zero effects).
    assert!(!s.finish_resize_drag());
    assert!(s.drain_effects().is_empty());

    // 2. Stack seam drag inside col 0 ([a, b]): only a & b resize; c & d untouched.
    s.dispatch(WmAction::BeginResizeStackSeam { col: 0, top_idx: 0 });
    let start_stack = cfg_pairs(&s.drain_effects());
    assert_eq!(start_stack.len(), 2);
    assert!(start_stack
        .iter()
        .all(|(w, cfg)| (*w == a || *w == b) && cfg.flags.resizing));

    s.dispatch(WmAction::ResizeStackSeam {
        col: 0,
        top_idx: 0,
        delta_px: 50.0,
    });
    let drag_stack = cfg_pairs(&s.drain_effects());
    assert!(drag_stack
        .iter()
        .all(|(w, cfg)| (*w == a || *w == b) && cfg.flags.resizing));
    let h_a = s.windows[&a].bounds.height;
    let h_b = s.windows[&b].bounds.height;

    // Cancel drag (e.g. Escape / blur) clears resizing and flushes final resizing == false.
    assert!(s.cancel_resize_drag());
    let cancel_stack = cfg_pairs(&s.drain_effects());
    assert_eq!(cancel_stack.len(), 2);
    assert!(cancel_stack
        .iter()
        .all(|(w, cfg)| (*w == a || *w == b) && !cfg.flags.resizing));
    close(
        cancel_stack.iter().find(|(w, _)| *w == a).unwrap().1.height,
        h_a,
    );
    close(
        cancel_stack.iter().find(|(w, _)| *w == b).unwrap().1.height,
        h_b,
    );

    // 3. Floating resize drag on `flt`: tiled panes stay untouched.
    let flt = open(&mut s, 14);
    s.dispatch(WmAction::ToggleFloating);
    s.drain_effects();

    // Non-floating window cannot start a floating resize drag.
    assert!(!s.begin_resize_floating(a));
    assert!(s.drain_effects().is_empty());

    s.dispatch(WmAction::BeginResizeFloating(flt));
    let flt_start = cfg_pairs(&s.drain_effects());
    assert_eq!(flt_start.len(), 1);
    assert_eq!(flt_start[0].0, flt);
    assert!(flt_start[0].1.flags.resizing);

    s.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 120.0,
        y: 80.0,
        width: 420.0,
        height: 310.0,
    });
    let flt_drag = cfg_pairs(&s.drain_effects());
    assert_eq!(flt_drag.len(), 1);
    assert_eq!(flt_drag[0].0, flt);
    assert!(flt_drag[0].1.flags.resizing);
    close(flt_drag[0].1.width, 420.0);
    close(flt_drag[0].1.height, 310.0);

    // Release at unchanged size still emits ConfigureWindow { resizing: false }!
    assert!(s.finish_resize_drag());
    let flt_end = cfg_pairs(&s.drain_effects());
    assert_eq!(flt_end.len(), 1);
    assert_eq!(flt_end[0].0, flt);
    assert!(!flt_end[0].1.flags.resizing);
    close(flt_end[0].1.width, 420.0);
    close(flt_end[0].1.height, 310.0);

    // 4. Closing a resizing window mid-drag clears its surviving partner's resizing flag.
    s.dispatch(WmAction::BeginResizeStackSeam { col: 0, top_idx: 0 });
    s.drain_effects();
    assert!(s.is_window_resizing(a) && s.is_window_resizing(b));
    s.dispatch(WmAction::CloseWindow(b));
    assert!(!s.has_active_resize_drag());
    assert!(!s.windows[&a].flags.resizing);
    let close_cfgs = cfg_pairs(&s.drain_effects());
    let close_a = close_cfgs.iter().find(|(w, _)| *w == a).unwrap().1;
    assert!(!close_a.flags.resizing);
}

#[test]
fn floating_terminal_snaps_content_height_excluding_titlebar_and_reclamps_on_constraints_update() {
    let (mut s, _o, _w1) = wm();
    const TITLEBAR_H: f32 = 26.0;
    assert_eq!(s.titlebar_height(), 0.0);
    s.set_titlebar_height(TITLEBAR_H);
    assert_eq!(s.titlebar_height(), TITLEBAR_H);

    // Direct SizeConstraints check: outer 315 with 26px titlebar -> 289 content -> 280 (14*20) + 26 = 306.
    let term_c = SizeConstraints {
        min_width: 180.0,
        min_height: 80.0,
        max_width: None,
        max_height: None,
        step_x: Some(10.0),
        step_y: Some(20.0),
        aspect_ratio: None,
    };
    let (cw, ch) = term_c.clamp_size_with_chrome_inset(315.0, 315.0, TITLEBAR_H);
    close(cw, 310.0);
    close(ch, 306.0);
    close((ch - TITLEBAR_H) % 20.0, 0.0);
    assert_eq!(
        term_c.clamp_size(315.0, 315.0),
        term_c.clamp_size_with_chrome_inset(315.0, 315.0, 0.0)
    );

    let mut spec = WindowSpec::new(SurfaceId(20), "term", "terminal");
    spec.constraints = term_c;
    let tiled = open(&mut s, 19);
    let flt = s.open_window(spec).unwrap();
    s.dispatch(WmAction::ToggleFloating);
    s.drain_effects();

    // Initial floating toggle already snaps content height (outer - titlebar) to step_y.
    let init_r = s.floating_rect(flt).unwrap();
    close((init_r.height - TITLEBAR_H) % 20.0, 0.0);
    close(s.windows[&flt].bounds.height, init_r.height);

    // ResizeFloating to 417 x 315 -> 410 x 306 (content 280 = 14 * 20, zero dead bottom margin!).
    s.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 40.0,
        y: 40.0,
        width: 417.0,
        height: 315.0,
    });
    let r = s.floating_rect(flt).unwrap();
    close(r.width, 410.0);
    close(r.height, 306.0);
    close((r.height - TITLEBAR_H) % 20.0, 0.0);
    let fx = s.drain_effects();
    let cfg = fx
        .iter()
        .find_map(|e| match e {
            WmEffect::ConfigureWindow {
                window, configure, ..
            } if *window == flt => Some(*configure),
            _ => None,
        })
        .expect("ConfigureWindow for resized floating terminal");
    close(cfg.height - TITLEBAR_H, 280.0);

    // Sub-floor request with min_height=60 (< FLOAT_MIN_HEIGHT - 26 = 74) snaps up cleanly to 4*20+26 = 106.
    let small_c = SizeConstraints {
        min_height: 60.0,
        ..term_c
    };
    assert!(s.set_window_constraints(flt, small_c));
    s.drain_effects();
    s.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 40.0,
        y: 40.0,
        width: 200.0,
        height: 50.0,
    });
    let r_min = s.floating_rect(flt).unwrap();
    assert!(r_min.height >= FLOAT_MIN_HEIGHT);
    close(r_min.height, 106.0);
    close((r_min.height - TITLEBAR_H) % 20.0, 0.0);
    s.drain_effects();

    // Live titlebar_height change (26 -> 30) re-clamps floating outer height and reconfigures.
    s.set_titlebar_height(30.0);
    let r_tb = s.floating_rect(flt).unwrap();
    close((r_tb.height - 30.0) % 20.0, 0.0);
    close(s.windows[&flt].bounds.height, r_tb.height);
    assert!(configures(&s.drain_effects()).contains(&flt));

    // Live font zoom (set_window_constraints): raises step_x/step_y and min_width above current width.
    let zoomed_c = SizeConstraints {
        min_width: 480.0,
        min_height: 120.0,
        max_width: None,
        max_height: None,
        step_x: Some(12.0),
        step_y: Some(24.0),
        aspect_ratio: None,
    };
    assert!(s.set_window_constraints(flt, zoomed_c));
    let r_zoom = s.floating_rect(flt).unwrap();
    close(r_zoom.width, 480.0);
    close(r_zoom.height, 150.0); // 120 (5*24) + 30 titlebar
    close((r_zoom.height - 30.0) % 24.0, 0.0);
    close(s.windows[&flt].bounds.width, r_zoom.width);
    close(s.windows[&flt].bounds.height, r_zoom.height);
    close(s.windows[&flt].local_rect.width, r_zoom.width);
    close(s.windows[&flt].local_rect.height, r_zoom.height);
    // Clip box must NOT stay clipped to the pre-zoom smaller width!
    let expected_clip = ClipBox::from_slab(s.windows[&flt].pose, s.windows[&flt].bounds);
    assert_eq!(s.windows[&flt].clip, Some(expected_clip));
    assert_eq!(configures(&s.drain_effects()), vec![flt]);

    // Updating constraints on a tiled window records them without spurious configures.
    assert!(s.set_window_constraints(tiled, zoomed_c));
    assert_eq!(s.windows[&tiled].constraints, zoomed_c);
    assert!(s.drain_effects().is_empty());
}

#[test]
fn clamp_size_with_chrome_inset_is_idempotent_across_fractional_chrome_and_steps() {
    let chromes = [0.0_f32, 20.1, 26.0, 26.3, 33.7, 37.9];
    let step_xs = [6.0_f32, 9.0, 9.3, 11.0, 14.7, 22.0];
    let mut step_ys: Vec<f32> = (10..=48).map(|s| s as f32).collect();
    step_ys.extend_from_slice(&[10.3, 13.7, 19.3, 24.6]);

    for &chrome in &chromes {
        for &sy in &step_ys {
            let c = SizeConstraints {
                min_width: 60.0,
                min_height: sy,
                max_width: None,
                max_height: None,
                step_x: Some(9.0),
                step_y: Some(sy),
                aspect_ratio: None,
            };
            for n in 1..=80u32 {
                for &offset in &[0.0_f32, 0.37 * sy] {
                    let raw_h = (n as f32) * sy + chrome + offset;
                    let (w1, h1) = c.clamp_size_with_chrome_inset(360.0, raw_h, chrome);
                    let (w2, h2) = c.clamp_size_with_chrome_inset(w1, h1, chrome);
                    assert_eq!(
                        (w2, h2),
                        (w1, h1),
                        "non-idempotent height clamp for chrome={chrome}, sy={sy}, n={n}, raw_h={raw_h}: first={h1}, second={h2}"
                    );
                }
            }
        }
        for &sx in &step_xs {
            let c = SizeConstraints {
                min_width: sx,
                min_height: 80.0,
                max_width: None,
                max_height: None,
                step_x: Some(sx),
                step_y: Some(20.0),
                aspect_ratio: None,
            };
            for m in 1..=100u32 {
                let raw_w = (m as f32) * sx;
                let (w1, h1) = c.clamp_size_with_chrome_inset(raw_w, 400.0, chrome);
                let (w2, h2) = c.clamp_size_with_chrome_inset(w1, h1, chrome);
                assert_eq!(
                    (w2, h2),
                    (w1, h1),
                    "non-idempotent width clamp for chrome={chrome}, sx={sx}, m={m}: first={w1}, second={w2}"
                );
            }
        }
    }

    // End-to-end WmState check with fractional titlebar_height = 20.1 and sy = 10.0, n = 51
    // (530.1): repeated relayout / place_workspace passes must never drop rows!
    let (mut s, _o, _w1) = wm();
    s.set_titlebar_height(20.1);
    let mut spec = WindowSpec::new(SurfaceId(90), "frac", "terminal");
    spec.constraints = SizeConstraints {
        min_width: 100.0,
        min_height: 40.0,
        max_width: None,
        max_height: None,
        step_x: Some(10.0),
        step_y: Some(10.0),
        aspect_ratio: None,
    };
    let flt = s.open_window(spec).unwrap();
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 50.0,
        y: 50.0,
        width: 300.0,
        height: 530.1,
    });
    let h_after_first = s.floating_rect(flt).unwrap().height;
    close(h_after_first, 530.1);
    for pass in 0..5 {
        s.relayout_all();
        assert_eq!(
            s.floating_rect(flt).unwrap().height,
            h_after_first,
            "relayout pass {pass} dropped row(s) with fractional titlebar_height=20.1"
        );
    }
}

#[test]
fn tick_output_advances_only_target_output_and_emits_no_cross_output_damage() {
    let mut s = WmState::new();
    let (out_a, ws_a) = s.add_output("fast", (800.0, 600.0), 1.0);
    let (out_b, ws_b) = s.add_output("slow", (800.0, 600.0), 1.0);

    let mut spec_a = WindowSpec::new(SurfaceId(1), "a1", "term");
    spec_a.workspace = Some(ws_a);
    let _wa1 = s.open_window(spec_a).unwrap();
    let mut spec_b = WindowSpec::new(SurfaceId(2), "b1", "term");
    spec_b.workspace = Some(ws_b);
    let _wb1 = s.open_window(spec_b).unwrap();
    s.workspaces.get_mut(&ws_a).unwrap().target_view_offset = 400.0;
    s.workspaces.get_mut(&ws_b).unwrap().target_view_offset = 400.0;
    let _ = s.drain_effects();

    assert!(s.has_pending_view_animation(out_a));
    assert!(s.has_pending_view_animation(out_b));

    assert!(s.tick_output(out_a, 1.0 / 240.0));
    assert!(s.workspaces[&ws_a].view_offset > 0.0);
    assert_eq!(
        s.workspaces[&ws_b].view_offset, 0.0,
        "tick_output(out_a) must not advance out_b's workspace view_offset"
    );
    let effects = s.drain_effects();
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, WmEffect::Damage { output } if *output == out_a)),
        "tick_output(out_a) must damage out_a"
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, WmEffect::Damage { output } if *output == out_b)),
        "tick_output(out_a) must NOT emit Damage for sibling out_b"
    );
}

#[test]
fn focus_dir_and_consume_or_expel_sync_layout_active_to_seat_focus() {
    let mut s = WmState::new();
    let (_out, ws) = s.add_output("main", (1200.0, 800.0), 1.0);
    let mut spec = |id: u64, title: &str| {
        let mut sp = WindowSpec::new(SurfaceId(id), title, "term");
        sp.workspace = Some(ws);
        s.open_window(sp).unwrap()
    };
    let a = spec(1, "a");
    let b = spec(2, "b");
    let c = spec(3, "c");

    // Sequence: stack c onto b (PivotWindow Left), move focus up/down, move left.
    s.dispatch(WmAction::PivotWindow { dir: Side::Left });
    assert_eq!(s.seat.keyboard_focus, Some(c));
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(s.seat.keyboard_focus, Some(b));
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.seat.keyboard_focus, Some(c));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.seat.keyboard_focus, Some(a));

    // Simulate a stale layout.active pointing at `a` while seat.keyboard_focus is on `c`.
    // focus_dir and with_focused_layout must navigate from seat.keyboard_focus (`c`), not `a`.
    let _ = s.update_focus_state(Some(c));
    s.workspaces.get_mut(&ws).unwrap().layout.focus_window(a);
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(
        s.seat.keyboard_focus,
        Some(b),
        "FocusDir(Up) from focused `c` must move up to `b`, not stay stuck on stale `a`"
    );

    // Again force stale layout.active = `a` while focused on `b`, then expel right: `b` moves,
    // not `a`.
    s.workspaces.get_mut(&ws).unwrap().layout.focus_window(a);
    s.dispatch(WmAction::ConsumeOrExpel(Side::Right));
    assert_eq!(s.seat.keyboard_focus, Some(b));
    assert_eq!(s.workspaces[&ws].layout.active_window(), Some(b));
    // `[a | c | b]`: moving Left from `b` lands on `c`.
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.seat.keyboard_focus, Some(c));
}

// --- Cmd+Enter (ToggleFullscreen) & Cmd+F (ToggleFullWidth) column-jump regression tests ---

fn save_strip_columns(s: &WmState, ws_id: WorkspaceId) -> Vec<crate::strip::Column> {
    let state = s.workspaces[&ws_id]
        .layout
        .save_state()
        .expect("strip saves state");
    let strip: StripLayout = serde_json::from_value(state).expect("strip deserializes");
    strip.columns
}

#[test]
fn fullscreen_on_stacked_column_preserves_stack_order_heights_and_split_group() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = s
        .open_window_split(
            WindowSpec::new(SurfaceId(11), "b", "test"),
            SplitPlacement::Horizontal,
        )
        .unwrap();
    // Adjust stack seam so A and B have custom non-equal heights.
    s.dispatch(WmAction::ResizeStackSeam {
        col: 0,
        top_idx: 0,
        delta_px: 80.0,
    });
    // Also add a side-by-side column C via vertical split so Col0 has a ColumnSplitGroup.
    let c = s
        .open_window_split(
            WindowSpec::new(SurfaceId(12), "c", "test"),
            SplitPlacement::Vertical,
        )
        .unwrap();
    s.dispatch(WmAction::FocusWindow(a));
    s.snap_views();

    let cols_before = save_strip_columns(&s, w1);
    assert_eq!(cols_before.len(), 2);
    assert_eq!(cols_before[0].panes.len(), 2);
    assert!(
        cols_before[0].split_group.is_some(),
        "Col0 must carry ColumnSplitGroup before fullscreen"
    );
    let rect_a_before = s.windows[&a].local_rect;
    let rect_b_before = s.windows[&b].local_rect;
    let rect_c_before = s.windows[&c].local_rect;

    // Cmd+Enter enter + collapse on stacked top pane A.
    s.dispatch(WmAction::ToggleFullscreen);
    assert!(s.windows[&a].flags.fullscreen);
    close(s.windows[&a].bounds.width, OUT.0);
    close(s.windows[&a].bounds.height, OUT.1);
    // Underlying columns must NOT mutate while fullscreen.
    assert_eq!(save_strip_columns(&s, w1).len(), 2);

    s.dispatch(WmAction::ToggleFullscreen);
    assert!(!s.windows[&a].flags.fullscreen);
    let cols_after = save_strip_columns(&s, w1);
    assert_eq!(cols_after.len(), 2, "must not create a 3rd column");
    assert_eq!(cols_after[0].panes, cols_before[0].panes);
    assert_eq!(cols_after[0].split_group, cols_before[0].split_group);
    assert_eq!(cols_after[1].panes, cols_before[1].panes);
    assert_eq!(cols_after[1].split_group, cols_before[1].split_group);
    assert_eq!(s.windows[&a].local_rect, rect_a_before);
    assert_eq!(s.windows[&b].local_rect, rect_b_before);
    assert_eq!(s.windows[&c].local_rect, rect_c_before);
    close(s.workspaces[&w1].target_view_offset, 0.0);
}

#[test]
fn fullscreen_on_right_column_stack_keeps_window_visible_on_collapse() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = s
        .open_window_split(
            WindowSpec::new(SurfaceId(11), "b", "test"),
            SplitPlacement::Vertical,
        )
        .unwrap();
    let c = s
        .open_window_split(
            WindowSpec::new(SurfaceId(12), "c", "test"),
            SplitPlacement::Horizontal,
        )
        .unwrap();
    // [Col0: A | Col1: B/C], focus B.
    s.dispatch(WmAction::FocusWindow(b));
    s.snap_views();
    let rect_b_before = s.windows[&b].local_rect;
    assert_eq!(save_strip_columns(&s, w1).len(), 2);
    close(s.workspaces[&w1].target_view_offset, 0.0);

    s.dispatch(WmAction::ToggleFullscreen);
    assert!(s.windows[&b].flags.fullscreen);
    s.dispatch(WmAction::ToggleFullscreen);
    s.snap_views();

    assert!(!s.windows[&b].flags.fullscreen);
    let cols_after = save_strip_columns(&s, w1);
    assert_eq!(cols_after.len(), 2, "must stay 2 columns [A | B/C]");
    assert_eq!(
        cols_after[0].panes.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![a]
    );
    assert_eq!(
        cols_after[1].panes.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![b, c]
    );
    assert_eq!(s.windows[&b].local_rect, rect_b_before);
    let screen_left = s.windows[&b].local_rect.x - s.workspaces[&w1].view_offset;
    let screen_right = screen_left + s.windows[&b].local_rect.width;
    assert!(
        screen_left >= 0.0 && screen_right <= OUT.0,
        "B must stay fully visible on screen after collapse ({screen_left}..{screen_right})"
    );
}

#[test]
fn fullscreen_on_floating_window_restores_floating_state_and_rect_on_collapse() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let flt = open(&mut s, 12);
    s.dispatch(WmAction::FocusWindow(flt));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 180.0,
        y: 120.0,
        width: 420.0,
        height: 280.0,
    });
    let rect_before = s.floating_rect(flt).expect("floating rect before");
    let rect_a_before = s.windows[&a].local_rect;
    let rect_b_before = s.windows[&b].local_rect;

    s.dispatch(WmAction::ToggleFullscreen);
    assert!(s.windows[&flt].flags.fullscreen);
    assert!(!s.is_floating_window(flt));
    close(s.windows[&flt].bounds.width, OUT.0);
    close(s.windows[&flt].bounds.height, OUT.1);

    s.dispatch(WmAction::ToggleFullscreen);
    assert!(!s.windows[&flt].flags.fullscreen);
    assert!(
        s.is_floating_window(flt),
        "floating window must return to floating layer after exiting fullscreen"
    );
    assert!(s.windows[&flt].flags.floating);
    assert_eq!(s.floating_rect(flt), Some(rect_before));
    assert_eq!(s.focused_window(), Some(flt));
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![a, b]);
    assert_eq!(s.windows[&a].local_rect, rect_a_before);
    assert_eq!(s.windows[&b].local_rect, rect_b_before);
}

#[test]
fn fullscreen_switch_between_windows_preserves_valid_view_offset() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    // Widen all 3 columns so switching across the strip scrolls target_view_offset significantly.
    for w in [a, b, c] {
        s.dispatch(WmAction::FocusWindow(w));
        s.dispatch(WmAction::ToggleFullWidth);
    }
    // 1. Remembered fullscreen switch: fullscreen A at offset 0, navigate to C at far right,
    //    then trigger fullscreen on C. Exiting C must NOT jump back to A's stale offset 0!
    s.dispatch(WmAction::FocusWindow(a));
    s.snap_views();
    close(s.workspaces[&w1].target_view_offset, 0.0);
    s.dispatch(WmAction::ToggleFullscreen);
    assert_eq!(s.workspaces[&w1].fullscreen_window, Some(a));

    s.dispatch(WmAction::FocusWindow(c));
    s.snap_views();
    let c_offset = s.workspaces[&w1].target_view_offset;
    assert!(
        c_offset > 1000.0,
        "C must be scrolled far right, got {c_offset}"
    );
    s.dispatch(WmAction::ToggleFullscreen);
    assert_eq!(s.workspaces[&w1].fullscreen_window, Some(c));
    assert_eq!(
        s.workspaces[&w1].saved_view_offset(),
        Some(c_offset),
        "switching from remembered fullscreen A to C must keep C's current offset, not A's stale 0.0"
    );
    s.dispatch(WmAction::ToggleFullscreen);
    close(s.workspaces[&w1].target_view_offset, c_offset);

    // 2. Direct presented fullscreen switch A -> B -> exit: B stays visible with a valid offset.
    s.dispatch(WmAction::FocusWindow(a));
    s.snap_views();
    s.set_window_fullscreen(a, true);
    s.set_window_fullscreen(b, true);
    assert_eq!(s.workspaces[&w1].fullscreen_window, Some(b));
    assert!(s.windows[&b].flags.fullscreen);
    assert!(!s.windows[&a].flags.fullscreen);
    s.set_window_fullscreen(b, false);
    s.snap_views();
    assert_eq!(s.workspaces[&w1].fullscreen_window, None);
    let max_off = s.workspaces[&w1]
        .layout
        .max_view_offset(s.layout_input(s.workspaces[&w1].output));
    let off = s.workspaces[&w1].target_view_offset;
    assert!(
        (0.0..=max_off).contains(&off),
        "view offset {off} out of [0, {max_off}]"
    );
    let b_left = s.windows[&b].local_rect.x - s.workspaces[&w1].view_offset;
    let b_right = b_left + s.windows[&b].local_rect.width;
    assert!(
        b_left >= 0.0 && b_right <= OUT.0,
        "B must remain visible after direct A -> B -> exit switch ({b_left}..{b_right})"
    );
}

#[test]
fn toggle_full_width_on_right_column_restores_pre_zoom_viewport_without_column_jump() {
    let (mut s, _, w1) = wm();
    // Build a 3-column [A(50%), B(50%), C(50%)] strip (overflows 1000px to 1495px).
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    // Reset all three columns to 50% width via preset cycling (index 1 = 0.5).
    for w in [a, b, c] {
        s.dispatch(WmAction::FocusWindow(w));
        // Cycle from 1/3 -> 0.5.
        s.dispatch(WmAction::CycleWidthPreset { forward: true });
        close(s.windows[&w].bounds.width, 485.0);
    }
    // View [A | B] at offset = 0, focused on B (right column).
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusWindow(b));
    s.snap_views();
    close(s.workspaces[&w1].target_view_offset, 0.0);
    let b_screen_x_before = s.windows[&b].local_rect.x - s.workspaces[&w1].view_offset;
    close(b_screen_x_before, 505.0);

    // Cmd+F expand B -> fills viewport width and scrolls to show B.
    s.dispatch(WmAction::ToggleFullWidth);
    s.snap_views();
    close(s.windows[&b].bounds.width, 980.0);
    assert!(s.workspaces[&w1].target_view_offset > 400.0);

    // Cmd+F collapse B -> viewport MUST return to [A | B] (offset = 0, B stays right column!).
    s.dispatch(WmAction::ToggleFullWidth);
    s.snap_views();
    close(s.windows[&b].bounds.width, 485.0);
    close(s.workspaces[&w1].target_view_offset, 0.0);
    close(
        s.windows[&b].local_rect.x - s.workspaces[&w1].view_offset,
        505.0,
    );
}

#[test]
fn toggle_full_width_preserves_column_split_group_across_zoom_in_and_out() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    // Start with A at custom 100% width and split vertically into [A(50%), B(50%)].
    let b = s
        .open_window_split(
            WindowSpec::new(SurfaceId(11), "b", "test"),
            SplitPlacement::Vertical,
        )
        .unwrap();
    let group_before = save_strip_columns(&s, w1)[1].split_group;
    assert!(group_before.is_some());

    // Zoom B full-width and collapse back.
    s.dispatch(WmAction::ToggleFullWidth);
    assert!(s.windows[&b].flags.maximized);
    assert_eq!(save_strip_columns(&s, w1)[1].split_group, group_before);
    s.dispatch(WmAction::ToggleFullWidth);
    assert!(!s.windows[&b].flags.maximized);
    assert_eq!(save_strip_columns(&s, w1)[1].split_group, group_before);

    // Closing split-born B still restores A cleanly using the preserved ColumnSplitGroup.
    s.dispatch(WmAction::CloseWindow(b));
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![a]);
    close(s.windows[&a].bounds.width, 980.0);
}

#[test]
fn toggle_full_width_while_fullscreen_exits_fullscreen_cleanly() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ToggleFullscreen);
    assert_eq!(s.workspaces[&w1].fullscreen_window, Some(b));
    assert!(s.windows[&b].flags.fullscreen);
    assert!(!s.windows[&b].flags.maximized);

    // Cmd+F while fullscreen must exit fullscreen first and expand to full-width cleanly.
    s.dispatch(WmAction::ToggleFullWidth);
    assert_eq!(s.workspaces[&w1].fullscreen_window, None);
    assert!(!s.windows[&b].flags.fullscreen);
    assert!(s.windows[&b].flags.maximized);
    close(s.windows[&b].bounds.width, 980.0);
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![a, b]);
}

#[test]
fn exit_fullscreen_clamps_and_refits_when_strip_changes_while_fullscreen() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    for w in [a, b, c] {
        s.dispatch(WmAction::FocusWindow(w));
        s.dispatch(WmAction::ToggleFullWidth);
    }
    // Focus C on far right (saved_view_offset ~ 1980), enter fullscreen on C.
    s.dispatch(WmAction::FocusWindow(c));
    s.snap_views();
    let saved = s.workspaces[&w1].target_view_offset;
    assert!(saved > 1500.0);
    s.dispatch(WmAction::ToggleFullscreen);

    // Close A and B while C is fullscreen so strip shrinks down to a single column (max_offset = 0).
    s.dispatch(WmAction::CloseWindow(a));
    s.dispatch(WmAction::CloseWindow(b));
    assert_eq!(s.workspaces[&w1].fullscreen_window, Some(c));

    // Exiting fullscreen must clamp target_view_offset to 0.0 and keep C on screen.
    s.dispatch(WmAction::ToggleFullscreen);
    s.snap_views();
    close(s.workspaces[&w1].target_view_offset, 0.0);
    close(s.workspaces[&w1].view_offset, 0.0);
    let left = s.windows[&c].local_rect.x - s.workspaces[&w1].view_offset;
    assert!(
        (0.0..OUT.0).contains(&left),
        "C must remain visible on screen after strip shrank during fullscreen (left={left})"
    );
}

#[test]
fn toggle_full_width_invalidates_saved_offset_when_user_navigates_away() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    for w in [a, b, c] {
        s.dispatch(WmAction::FocusWindow(w));
        s.dispatch(WmAction::CycleWidthPreset { forward: true });
    }
    // View [A | B] at offset 0, zoom B full-width (saves offset 0).
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusWindow(b));
    s.snap_views();
    s.dispatch(WmAction::ToggleFullWidth);
    assert!(s.workspaces[&w1].full_width_restore.is_some());

    // Explicitly moving right to C invalidates B's saved full-width offset.
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.focused_window(), Some(c));
    assert_eq!(s.workspaces[&w1].full_width_restore, None);
}

#[test]
fn exit_fullscreen_refits_after_reordering_columns_while_fullscreen() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    let d = open(&mut s, 13);
    for w in [a, b, c, d] {
        s.dispatch(WmAction::FocusWindow(w));
        s.dispatch(WmAction::ToggleFullWidth);
    }
    // Focus A at offset 0, enter fullscreen, then reorder A all the way to the right (content
    // width stays identical, only column order changes).
    s.dispatch(WmAction::FocusWindow(a));
    s.snap_views();
    close(s.workspaces[&w1].target_view_offset, 0.0);
    s.dispatch(WmAction::ToggleFullscreen);
    for _ in 0..3 {
        s.dispatch(WmAction::MoveDir(Direction::Right));
    }
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![b, c, d, a]);
    assert_eq!(s.focused_window(), Some(a));

    // Exiting fullscreen must refit A onto screen instead of stranding A at x ~ 2980 with offset 0!
    s.dispatch(WmAction::ToggleFullscreen);
    s.snap_views();
    assert_eq!(s.focused_window(), Some(a));
    let left = s.windows[&a].local_rect.x - s.workspaces[&w1].view_offset;
    let right = left + s.windows[&a].local_rect.width;
    assert!(
        left >= 0.0 && right <= OUT.0,
        "reordered fullscreen window A must remain visible on screen after exit ({left}..{right})"
    );
}

#[test]
fn exit_fullscreen_clamps_saved_offset_without_follow_when_strip_shrinks() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    for w in [a, b, c] {
        s.dispatch(WmAction::FocusWindow(w));
        s.dispatch(WmAction::ToggleFullWidth);
    }
    // View C at the far right (saved_far ~ 1980), then trigger client-style unfocused fullscreen
    // on off-screen A (`keep_active_visible == false`), so exiting fullscreen restores the saved
    // offset without running the follow-active path.
    s.dispatch(WmAction::FocusWindow(c));
    s.snap_views();
    let saved_far = s.workspaces[&w1].target_view_offset;
    assert!(saved_far > 1500.0);
    s.set_window_fullscreen(a, true);
    assert!(
        !s.workspaces[&w1]
            .fullscreen_restore
            .expect("fullscreen restore")
            .keep_active_visible
    );

    // Close C while A is fullscreen so `max_view_offset` shrinks well below `saved_far`.
    s.dispatch(WmAction::CloseWindow(c));
    let max_after_shrink = s.workspaces[&w1]
        .layout
        .max_view_offset(s.layout_input(s.workspaces[&w1].output));
    assert!(max_after_shrink < saved_far - 500.0);

    // Exiting fullscreen must clamp `target_view_offset` to `max_after_shrink` (not leave stale
    // `saved_far` overhanging past the strip!).
    s.set_window_fullscreen(a, false);
    close(s.workspaces[&w1].target_view_offset, max_after_shrink);
}

#[test]
fn full_width_collapse_refits_when_saved_offset_no_longer_frames_active_column() {
    let (mut s, _, w1) = wm();
    // Build 5 equal 50% columns [A, B, C, D, E] so closing A & B while C is full-width shifts C
    // to col 0 (x = 10..495) while the clamped saved offset (495) only frames [D | E] (495..1495).
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    let d = open(&mut s, 13);
    let e = open(&mut s, 14);
    for w in [a, b, c, d, e] {
        s.dispatch(WmAction::FocusWindow(w));
        // Cycle from 0.2 -> 1/3 -> 0.5.
        s.dispatch(WmAction::CycleWidthPreset { forward: true });
        s.dispatch(WmAction::CycleWidthPreset { forward: true });
        close(s.windows[&w].bounds.width, 485.0);
    }
    // View [C | D] at offset = 990, focused on C, then expand C full-width (saves offset = 990).
    s.dispatch(WmAction::FocusWindow(d));
    s.dispatch(WmAction::FocusWindow(c));
    s.snap_views();
    let saved_c = s.workspaces[&w1].target_view_offset;
    assert!(
        saved_c > 900.0,
        "expected C framed around offset 990, got {saved_c}"
    );
    s.dispatch(WmAction::ToggleFullWidth);
    assert_eq!(
        s.workspaces[&w1].full_width_restore,
        Some(FullWidthRestore {
            window: c,
            saved_view_offset: saved_c,
        })
    );

    // Close A & B while C is full-width: strip becomes [C, D, E] (max_offset = 495) with C at
    // x = 10..495, completely off-screen left at clamped saved offset 495!
    s.dispatch(WmAction::CloseWindow(a));
    s.dispatch(WmAction::CloseWindow(b));
    assert!(s.workspaces[&w1].full_width_restore.is_some());

    // Collapse C: fit check must reject clamped saved offset 495 and refit C to offset 0!
    s.dispatch(WmAction::ToggleFullWidth);
    s.snap_views();
    close(s.workspaces[&w1].target_view_offset, 0.0);
    let left = s.windows[&c].local_rect.x - s.workspaces[&w1].view_offset;
    let right = left + s.windows[&c].local_rect.width;
    assert!(
        left >= 0.0 && right <= OUT.0,
        "C must remain visible on screen after peers closed while full-width ({left}..{right})"
    );
}

#[test]
fn focus_window_anywhere_and_resize_focused_coupled_clear_full_width_restore() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
    for w in [a, b, c] {
        s.dispatch(WmAction::FocusWindow(w));
        s.dispatch(WmAction::CycleWidthPreset { forward: true });
    }

    // 1. `FocusWindow` (`focus_window_anywhere`) to another window clears `full_width_restore`.
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusWindow(b));
    s.snap_views();
    s.dispatch(WmAction::ToggleFullWidth);
    assert!(s.workspaces[&w1].full_width_restore.is_some());
    s.dispatch(WmAction::FocusWindow(c));
    assert_eq!(s.workspaces[&w1].full_width_restore, None);

    // 2. `ResizeFocusedCoupled` with horizontal `dx_px != 0` clears `full_width_restore`.
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ToggleFullWidth); // collapse previous full-width
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusWindow(b));
    s.snap_views();
    s.dispatch(WmAction::ToggleFullWidth); // expand B again (sets full_width_restore)
    assert!(s.workspaces[&w1].full_width_restore.is_some());
    s.dispatch(WmAction::ResizeFocusedCoupled {
        dx_px: -40.0,
        dy_px: 0.0,
    });
    assert_eq!(s.workspaces[&w1].full_width_restore, None);
}

// --- Omnidirectional Move (Left / Up Prepend) & Floating Visitor Model (t700 Lane D) ---

#[test]
fn move_dir_left_at_grid_col_zero_prepends_cell_emits_world_origin_shift_and_guards_churn() {
    let (mut s, o, w0) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::FocusWindow(a));
    let w0_origin_before = s.workspaces[&w0].world_origin;
    s.drain_effects();

    // MoveDir(Left) from strip col 0 at grid_col == 0 prepends a new workspace at (0, 0),
    // shifts `w0` to (0, 1), and emits WorldOriginShift with exact X delta.
    s.dispatch(WmAction::MoveDir(Direction::Left));
    let w_new = s.active_workspace().expect("active ws");
    assert_ne!(w_new, w0);
    assert_eq!(s.active_grid_pos(o), Some((0, 0)));
    assert_eq!(s.grid_pos(w0), Some((0, 1)));
    assert_eq!(ws_of(&s, a), w_new);
    assert_eq!(ws_of(&s, b), w0);
    assert_eq!(s.focused_window(), Some(a));
    close(s.windows[&a].bounds.width, 980.0);
    close(s.windows[&b].bounds.width, 980.0);

    let expected_dx = s.workspaces[&w0].world_origin.x - w0_origin_before.x;
    assert!(expected_dx >= OUT.0 + s.workspace_x_spacing - 1e-3);
    let fx = s.drain_effects();
    let shift = fx
        .iter()
        .find_map(|e| match e {
            WmEffect::WorldOriginShift { output, delta } if *output == o => Some(*delta),
            _ => None,
        })
        .expect("WorldOriginShift emitted on left prepend");
    close(shift[0], expected_dx);
    close(shift[1], 0.0);
    close(shift[2], 0.0);
    assert_no_visible_window_overlaps(&s, o, "after left prepend");

    // Grid invariants: row 0 = [w_new, w0, +1], row 1 = [+1], flattened == out.workspaces.
    assert_eq!(s.workspace_grid(o).len(), 2);
    assert_eq!(s.workspace_grid(o)[0].len(), 3);
    assert_eq!(s.workspace_grid(o)[0][0], w_new);
    assert_eq!(s.workspace_grid(o)[0][1], w0);
    let flat: Vec<WorkspaceId> = s.workspace_grid(o).iter().flatten().copied().collect();
    assert_eq!(flat, s.outputs[&o].workspaces);

    // Anti-churn guard: repeating MoveDir(Left) on sole window `a` in unnamed (0, 0) is a no-op!
    s.dispatch(WmAction::MoveDir(Direction::Left));
    assert_eq!(s.active_workspace(), Some(w_new));
    assert_eq!(s.workspace_grid(o)[0].len(), 3);
    assert!(s
        .drain_effects()
        .iter()
        .all(|e| !matches!(e, WmEffect::WorldOriginShift { .. })));

    // Named cell at (0, 0) with sole window STILL allows left prepend (named cell survives empty).
    s.workspaces.get_mut(&w_new).unwrap().named = true;
    s.workspaces.get_mut(&w_new).unwrap().name = "inbox".to_owned();
    s.dispatch(WmAction::MoveDir(Direction::Left));
    let w_named_left = s.active_workspace().unwrap();
    assert_ne!(w_named_left, w_new);
    assert_eq!(s.grid_pos(w_named_left), Some((0, 0)));
    assert_eq!(s.grid_pos(w_new), Some((0, 1)));
    assert_eq!(s.grid_pos(w0), Some((0, 2)));

    // Snapshot round-trip after left prepend preserves 2D grid coordinates cleanly.
    let snap = s.snapshot();
    let mut fresh = WmState::new();
    fresh.gap = 10.0;
    fresh.pad = 10.0;
    let _ = fresh.add_output("main", OUT, 1.0);
    let la = open(&mut fresh, 100);
    let lb = open(&mut fresh, 101);
    let remap = BTreeMap::from([(a, la), (b, lb)]);
    assert!(fresh.restore_snapshot(&snap, &remap));
    assert_eq!(fresh.grid_pos(ws_of(&fresh, la)), Some((0, 0)));
    assert_eq!(fresh.grid_pos(ws_of(&fresh, lb)), Some((0, 2)));
}

#[test]
fn move_dir_up_at_grid_row_zero_prepends_row_emits_world_origin_shift_and_guards_churn() {
    let (mut s, o, w0) = wm();
    s.workspace_z_spacing = 45.0;
    let a = open(&mut s, 10);
    let b = s
        .open_window_split(
            WindowSpec::new(SurfaceId(11), "b", "test"),
            SplitPlacement::Horizontal,
        )
        .unwrap();
    // Stacked column [a / b], b is at p == 1 -> first MoveDir(Up) swaps b above a within column!
    s.dispatch(WmAction::MoveDir(Direction::Up));
    assert_eq!(ws_of(&s, b), w0);
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![b, a]);

    // Now b is at p == 0 AND grid_row == 0 -> MoveDir(Up) prepends a new top row [w_top]
    // pushing `w0` (with `a`) to row 1 and emitting WorldOriginShift [0.0, dy, dz]!
    let w0_origin_before = s.workspaces[&w0].world_origin;
    s.drain_effects();
    s.dispatch(WmAction::MoveDir(Direction::Up));
    let w_top = s.active_workspace().unwrap();
    assert_ne!(w_top, w0);
    assert_eq!(s.active_grid_pos(o), Some((0, 0)));
    assert_eq!(s.grid_pos(w0), Some((1, 0)));
    assert_eq!(ws_of(&s, b), w_top);
    assert_eq!(ws_of(&s, a), w0);
    assert_eq!(s.focused_window(), Some(b));

    let expected_dy = s.workspaces[&w0].world_origin.y - w0_origin_before.y;
    let expected_dz = s.workspaces[&w0].world_origin.z - w0_origin_before.z;
    assert!(expected_dy <= -(OUT.1 + s.workspace_y_spacing) + 1e-3);
    close(expected_dz, -45.0);
    let fx = s.drain_effects();
    let shift = fx
        .iter()
        .find_map(|e| match e {
            WmEffect::WorldOriginShift { output, delta } if *output == o => Some(*delta),
            _ => None,
        })
        .expect("WorldOriginShift emitted on up prepend");
    close(shift[0], 0.0);
    close(shift[1], expected_dy);
    close(shift[2], expected_dz);
    assert_no_visible_window_overlaps(&s, o, "after up prepend");

    // Grid invariants: 3 rows ([w_top, +1], [w0, +1], [+1]).
    assert_eq!(s.workspace_grid(o).len(), 3);
    assert_eq!(s.workspace_grid(o)[0].len(), 2);
    assert_eq!(s.workspace_grid(o)[1].len(), 2);
    assert_eq!(s.workspace_grid(o)[2].len(), 1);

    // Anti-churn guard: repeating MoveDir(Up) while row 0 only has lone `b` in unnamed cell is no-op!
    s.dispatch(WmAction::MoveDir(Direction::Up));
    assert_eq!(s.active_workspace(), Some(w_top));
    assert_eq!(s.workspace_grid(o).len(), 3);
    assert!(s
        .drain_effects()
        .iter()
        .all(|e| !matches!(e, WmEffect::WorldOriginShift { .. })));

    // Adding a sibling cell at (0, 1) means row 0 has another populated cell, so MoveDir(Up)
    // from (0, 1) prepends cleanly even though (0, 1) holds a single window!
    s.dispatch(WmAction::FocusDir(Direction::Right));
    let c = open(&mut s, 12);
    assert_eq!(s.active_grid_pos(o), Some((0, 1)));
    let w_top_before = s.workspaces[&w_top].world_origin;
    s.drain_effects();
    s.dispatch(WmAction::MoveDir(Direction::Up));
    assert_eq!(s.active_grid_pos(o), Some((0, 0)));
    assert_eq!(s.grid_pos(w_top), Some((1, 0)));
    assert_eq!(s.grid_pos(w0), Some((2, 0)));
    assert_eq!(ws_of(&s, c), s.active_workspace().unwrap());
    let shift2 = s
        .drain_effects()
        .iter()
        .find_map(|e| match e {
            WmEffect::WorldOriginShift { output, delta } if *output == o => Some(*delta),
            _ => None,
        })
        .expect("WorldOriginShift when moving from (0, 1) up");
    close(shift2[0], 0.0);
    close(
        shift2[1],
        s.workspaces[&w_top].world_origin.y - w_top_before.y,
    );
    close(shift2[2], -45.0);
}

#[test]
fn floating_visitor_follows_active_workspace_while_pinned_stays_parked_and_toggle_pin_configures() {
    let (mut s, o, w0) = wm();
    let a = open(&mut s, 10);
    let v1 = open(&mut s, 11);
    let v2 = open(&mut s, 12);
    let p = open(&mut s, 13);

    // Float v1, v2 (visitors by default) and p (pinned).
    for (win, pos) in [
        (v1, (100.0, 80.0)),
        (v2, (220.0, 120.0)),
        (p, (340.0, 160.0)),
    ] {
        s.dispatch(WmAction::FocusWindow(win));
        s.dispatch(WmAction::ToggleFloating);
        s.dispatch(WmAction::MoveFloating {
            window: win,
            x: pos.0,
            y: pos.1,
        });
    }
    assert!(!s.windows[&v1].flags.float_pinned);
    assert!(!s.windows[&v2].flags.float_pinned);
    assert!(!s.windows[&p].flags.float_pinned);
    assert_eq!(s.workspaces[&w0].floating, vec![v1, v2, p]);

    // ToggleFloatPin on tiled `a` is a no-op; on floating `p` flips flag + emits Configure + Damage.
    s.drain_effects();
    s.dispatch(WmAction::ToggleFloatPin(a));
    assert!(!s.windows[&a].flags.float_pinned);
    assert!(s.drain_effects().is_empty());

    s.dispatch(WmAction::ToggleFloatPin(p));
    assert!(s.windows[&p].flags.float_pinned);
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::Damage { output: o }));
    assert!(fx.iter().any(|e| matches!(
        e,
        WmEffect::ConfigureWindow { window, configure, .. }
            if *window == p && configure.flags.float_pinned
    )));

    let v1_rect = s.floating_rect(v1).unwrap();
    let v2_rect = s.floating_rect(v2).unwrap();

    // Switch to a second workspace: visitors v1, v2 migrate preserving rect & stacking order;
    // pinned `p` stays parked on `w0`!
    let w1 = s.create_workspace(o, "work").unwrap();
    let mut spec_b = WindowSpec::new(SurfaceId(14), "b", "test");
    spec_b.workspace = Some(w1);
    let b = s.open_window(spec_b).unwrap();

    s.dispatch(WmAction::SwitchWorkspace(w1));
    assert_eq!(ws_of(&s, v1), w1);
    assert_eq!(ws_of(&s, v2), w1);
    assert_eq!(ws_of(&s, p), w0);
    assert_eq!(s.workspaces[&w1].floating, vec![v1, v2]);
    assert_eq!(s.workspaces[&w0].floating, vec![p]);
    assert_eq!(s.floating_rect(v1), Some(v1_rect));
    assert_eq!(s.floating_rect(v2), Some(v2_rect));
    assert_eq!(s.focused_window(), Some(b));

    // MoveDir(Right) across grid carries visitors along too!
    let c = open(&mut s, 15);
    s.dispatch(WmAction::MoveDir(Direction::Right));
    let w1_right = s.active_workspace().unwrap();
    assert_ne!(w1_right, w1);
    assert_eq!(ws_of(&s, c), w1_right);
    assert_eq!(ws_of(&s, v1), w1_right);
    assert_eq!(ws_of(&s, v2), w1_right);
    assert_eq!(ws_of(&s, p), w0);

    // Snapshot & restore preserves `float_pinned` faithfully!
    let snap = s.snapshot();
    let mut dst = WmState::new();
    dst.gap = 10.0;
    dst.pad = 10.0;
    let _ = dst.add_output("main", OUT, 1.0);
    let mut remap = BTreeMap::new();
    for (idx, w) in snap.windows.iter().enumerate() {
        remap.insert(w.id, open(&mut dst, 200 + idx as u64));
    }
    assert!(dst.restore_snapshot(&snap, &remap));
    assert!(dst.windows[&remap[&p]].flags.float_pinned);
    assert!(!dst.windows[&remap[&v1]].flags.float_pinned);
    assert!(!dst.windows[&remap[&v2]].flags.float_pinned);
}

#[test]
fn initial_float_uses_balanced_65x70_proportion_and_move_floating_to_workspace_migrates_and_raises()
{
    let (mut s, o, w0) = wm();
    let mut spec = WindowSpec::new(SurfaceId(10), "w", "test");
    spec.constraints = SizeConstraints {
        min_width: 180.0,
        min_height: 120.0,
        max_width: Some(600.0),
        max_height: None,
        step_x: None,
        step_y: None,
        aspect_ratio: None,
    };
    let a = s.open_window(spec).unwrap();
    let b = open(&mut s, 11);

    // Unconstrained window `b` floats centered at 65% x 70% of 1000 x 600 = 650 x 420.
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ToggleFloating);
    let rb = s.floating_rect(b).unwrap();
    close(rb.width, OUT.0 * FLOAT_DEFAULT_WIDTH_SHARE);
    close(rb.height, OUT.1 * FLOAT_DEFAULT_HEIGHT_SHARE);
    close(rb.center().x, OUT.0 * 0.5);
    close(rb.center().y, OUT.1 * 0.5);

    // Constrained window `a` (max_width = 600) clamps width to 600 while height gets 70% (420).
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::ToggleFloating);
    let ra = s.floating_rect(a).unwrap();
    close(ra.width, 600.0);
    close(ra.height, OUT.1 * FLOAT_DEFAULT_HEIGHT_SHARE);

    // MoveFloatingToWorkspace migrates `b` to `w1`, clamps origin, raises it to front, and relayouts.
    let w1 = s.create_workspace(o, "dest").unwrap();
    s.dispatch(WmAction::MoveFloatingToWorkspace {
        window: b,
        workspace: w1,
        x: 150.0,
        y: -50.0,
    });
    assert_eq!(ws_of(&s, b), w1);
    assert_eq!(s.workspaces[&w1].floating, vec![b]);
    assert_eq!(s.workspaces[&w0].floating, vec![a]);
    let moved_b = s.floating_rect(b).unwrap();
    close(moved_b.x, 150.0);
    close(moved_b.y, 0.0); // clamped to working_area.y
    close(
        s.windows[&b].pose.translation.y,
        s.workspaces[&w1].world_origin.y,
    );

    // Migrating `a` onto `w1` raises `a` above `b`.
    s.dispatch(WmAction::MoveFloatingToWorkspace {
        window: a,
        workspace: w1,
        x: 200.0,
        y: 80.0,
    });
    assert_eq!(s.workspaces[&w1].floating, vec![b, a]);
    assert!(s.windows[&a].pose.translation.z > s.windows[&b].pose.translation.z);
}

#[test]
fn dynamic_geometric_focus_dir_navigates_through_floating_panes_raises_them_and_crosses_edges() {
    let (mut s, o, w0) = wm();
    // Two side-by-side tiled panes [a | b] + centered floating visitor `f`.
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let f = open(&mut s, 12);
    s.dispatch(WmAction::FocusWindow(f));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: f,
        x: 350.0,
        y: 150.0,
        width: 300.0,
        height: 300.0,
    });
    // Also add a second buried floating window `f_back` on the left so we verify raising.
    let f_back = open(&mut s, 13);
    s.dispatch(WmAction::FocusWindow(f_back));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: f_back,
        x: 350.0,
        y: 150.0,
        width: 300.0,
        height: 300.0,
    });
    // Focus `f` via FocusWindow -> raises `f` above `f_back`!
    s.dispatch(WmAction::FocusWindow(f));
    assert_eq!(s.workspaces[&w0].floating, vec![f_back, f]);
    // Remove `f_back` for clean [a | f | b] horizontal traversal check.
    s.dispatch(WmAction::CloseWindow(f_back));

    // From left pane `a`: Right -> `f` FIRST -> Right -> `b` -> Right -> (0, 1) empty viewport!
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(
        s.focused_window(),
        Some(f),
        "a -> Right selects centered f first"
    );
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(
        s.focused_window(),
        Some(b),
        "f -> Right selects right pane b"
    );
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(
        s.active_grid_pos(o),
        Some((0, 1)),
        "b -> Right crosses to (0, 1)"
    );
    // Visitor `f` rode along onto (0, 1) and is focused; pressing Right again does NOT churn!
    assert_eq!(ws_of(&s, f), s.active_workspace().unwrap());
    assert_eq!(s.focused_window(), Some(f));
    let w01 = s.active_workspace().unwrap();
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(
        s.active_workspace(),
        Some(w01),
        "visitor-only anti-treadmill prevents churning empty viewports"
    );

    // Step Left back to w0 -> lands on `b` (visitor `f` rides back), then Left -> `f` -> Left -> `a`!
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.active_workspace(), Some(w0));
    assert_eq!(s.focused_window(), Some(b));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(f));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(a));

    // Vertical traversal: split `a` horizontally into [a / a_bot] and move `f` over col 0 center.
    let a_bot = s
        .open_window_split(
            WindowSpec::new(SurfaceId(14), "a_bot", "test"),
            SplitPlacement::Horizontal,
        )
        .unwrap();
    s.dispatch(WmAction::MoveFloating {
        window: f,
        x: 100.0,
        y: 150.0,
    });
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.focused_window(), Some(f), "a -> Down selects f first");
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.focused_window(), Some(a_bot), "f -> Down selects a_bot");
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(s.focused_window(), Some(f), "a_bot -> Up selects f first");
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(s.focused_window(), Some(a), "f -> Up selects a");

    // Focusing a buried floating window via FocusDir raises it to the front of ws.floating!
    let f2 = open(&mut s, 15);
    s.dispatch(WmAction::FocusWindow(f2));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: f2,
        x: 600.0,
        y: 150.0,
        width: 260.0,
        height: 260.0,
    });
    // Stack is [f, f2] (`f` is buried behind `f2`). FocusDir(Left) from `f2` picks `f` and raises it!
    assert_eq!(s.workspaces[&w0].floating, vec![f, f2]);
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(f));
    assert_eq!(s.workspaces[&w0].floating, vec![f2, f]);
}

#[test]
fn tabbed_column_switches_tabs_while_floating_visitor_is_visible() {
    let (mut s, o, w0) = wm();
    let a = open(&mut s, 30);
    let b = s
        .open_window_split(
            WindowSpec::new(SurfaceId(31), "tab-b", "test"),
            SplitPlacement::Horizontal,
        )
        .unwrap();
    s.dispatch(WmAction::ToggleTabbed);
    assert_eq!(s.focused_window(), Some(b));
    assert!(!s.windows[&a].visible && s.windows[&b].visible);

    // Park a floating visitor in a corner of the same workspace (and also test after switching
    // to another workspace and back so visitors follow along).
    let flt = open(&mut s, 32);
    s.dispatch(WmAction::FocusWindow(flt));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 680.0,
        y: 360.0,
        width: 280.0,
        height: 200.0,
    });
    s.dispatch(WmAction::FocusWindow(b));
    assert_eq!(s.focused_window(), Some(b));

    // Up switches to hidden tab `a`; Down switches back to hidden tab `b`!
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(
        s.focused_window(),
        Some(a),
        "FocusDir(Up) must switch tabs inside a tabbed column even with a visible float"
    );
    assert!(s.windows[&a].visible && !s.windows[&b].visible);
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(
        s.focused_window(),
        Some(b),
        "FocusDir(Down) must switch back to lower tab with a visible float"
    );
    assert!(!s.windows[&a].visible && s.windows[&b].visible);

    // At the bottom tab `b`, pressing Down again exits the tab stack cleanly (reaches float or
    // crosses to row below).
    let row_below = s.outputs[&o].workspace_grid[1][0];
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert!(
        s.focused_window() == Some(flt) || s.active_workspace() == Some(row_below),
        "at bottom tab, Down should fall through to geometric focus / neighbor workspace"
    );
    assert!(s.workspaces[&w0].floating.contains(&flt) || s.active_workspace() == Some(row_below));
}

#[test]
fn default_centered_float_over_single_pane_is_reachable_and_never_ping_pongs() {
    let (mut s, o, w0) = wm();
    let a = open(&mut s, 40);
    let f = open(&mut s, 41);
    s.dispatch(WmAction::FocusWindow(f));
    s.dispatch(WmAction::ToggleFloating);
    // `f` is default-centered directly over lone full-width tiled pane `a`.
    assert_eq!(s.workspaces[&w0].floating, vec![f]);

    // Horizontal cycle: a --Right--> f --Right--> (0, 1); back Left -> a; no ping-pong!
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(
        s.focused_window(),
        Some(f),
        "Right from lone tiled pane must reach default-centered float"
    );
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(
        s.active_grid_pos(o),
        Some((0, 1)),
        "second Right from centered float must cross to (0, 1) without ping-ponging back to a"
    );

    // Return to w0, focus centered `f`, then Left steps cleanly back onto `a`.
    s.dispatch(WmAction::SwitchWorkspace(w0));
    s.dispatch(WmAction::FocusWindow(f));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(
        s.focused_window(),
        Some(a),
        "Left from centered float must step back onto underlying tiled pane a"
    );

    // Vertical cycle: a --Down--> f --Down--> (1, 0); from f, Up -> a!
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(
        s.focused_window(),
        Some(f),
        "Down from lone tiled pane must reach default-centered float"
    );
    s.dispatch(WmAction::FocusDir(Direction::Up));
    assert_eq!(
        s.focused_window(),
        Some(a),
        "Up from centered float must step back onto underlying tiled pane a"
    );
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(s.focused_window(), Some(f));
    s.dispatch(WmAction::FocusDir(Direction::Down));
    assert_eq!(
        s.active_grid_pos(o),
        Some((1, 0)),
        "second Down from centered float must cross to (1, 0) without ping-pong"
    );

    // Off-center float shifted right inside `a` ALSO must never ping-pong on repeated Right!
    s.dispatch(WmAction::SwitchWorkspace(w0));
    s.dispatch(WmAction::ResizeFloating {
        window: f,
        x: 240.0,
        y: 90.0,
        width: 600.0,
        height: 400.0,
    });
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.focused_window(), Some(f));
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(
        s.active_grid_pos(o),
        Some((0, 1)),
        "off-center float inside lone pane must not ping-pong back to a on Right"
    );
}

#[test]
fn unfloating_settles_into_column_slot_by_horizontal_center_and_resets_pin() {
    let (mut s, _o, w0) = wm();
    // Two columns [a | b]: col 0 center ~252.5, col 1 center ~747.5.
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let flt = open(&mut s, 12);
    s.dispatch(WmAction::FocusWindow(flt));
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::ToggleFloatPin(flt));
    assert!(s.windows[&flt].flags.float_pinned);

    // 1. Center between a and b (cx = 500) -> inserts at column slot 1: [a | flt | b]!
    s.dispatch(WmAction::ResizeFloating {
        window: flt,
        x: 350.0,
        y: 120.0,
        width: 300.0,
        height: 300.0,
    });
    s.dispatch(WmAction::ToggleFloating);
    assert!(!s.is_floating_window(flt));
    assert!(!s.windows[&flt].flags.float_pinned);
    assert_eq!(s.focused_window(), Some(flt));
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![a, flt, b]);
    assert_eq!(save_strip_columns(&s, w0).len(), 3);

    // 2. Float again, move to left of col 0 (cx = 160 < 252.5) -> settles at slot 0: [flt | a | b]!
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::MoveFloating {
        window: flt,
        x: 10.0,
        y: 120.0,
    });
    s.dispatch(WmAction::ToggleFloating);
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![flt, a, b]);
    assert_eq!(save_strip_columns(&s, w0).len(), 3);

    // 3. Float again, move to right of col 1 (cx = 840 > 747.5) -> settles at slot 2: [a | b | flt]!
    s.dispatch(WmAction::ToggleFloating);
    s.dispatch(WmAction::MoveFloating {
        window: flt,
        x: 690.0,
        y: 120.0,
    });
    s.dispatch(WmAction::ToggleFloating);
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![a, b, flt]);
    assert_eq!(save_strip_columns(&s, w0).len(), 3);
}

#[test]
fn z_stack_open_cycle_promote_swap_pop_out_round_trip_and_attach() {
    let (mut s, o, w0) = wm();
    let term = open(&mut s, 10);
    assert_eq!(s.focused_window(), Some(term));

    // open_window_in_z_stack(promote = false) keeps focus on root and records z_stack_home.
    let chat = s
        .open_window_in_z_stack(term, WindowSpec::new(SurfaceId(11), "chat", "chat"), false)
        .expect("open chat behind term");
    assert_eq!(s.focused_window(), Some(term));
    assert_eq!(s.windows[&chat].z_stack_home, Some(term));
    assert_eq!(s.z_stack_siblings(term), vec![term, chat]);
    assert_eq!(s.z_stack_depth_of(term), 0);
    assert_eq!(s.z_stack_depth_of(chat), 1);
    assert!(s.is_z_stack_front(term));
    assert!(!s.is_z_stack_front(chat));

    // open_window_in_z_stack(promote = true) promotes & focuses the new layer.
    let notes = s
        .open_window_in_z_stack(term, WindowSpec::new(SurfaceId(12), "notes", "notes"), true)
        .expect("open notes promoted");
    assert_eq!(s.focused_window(), Some(notes));
    assert_eq!(s.windows[&notes].z_stack_home, Some(term));
    assert_eq!(s.z_stack_siblings(term), vec![notes, term, chat]);
    assert_eq!(s.z_stack_depth_of(notes), 0);
    assert_eq!(s.z_stack_depth_of(term), 1);
    assert_eq!(s.z_stack_depth_of(chat), 2);

    // CycleZStack forward / backward rotate layers and update focus.
    s.dispatch(WmAction::CycleZStack { forward: true });
    assert_eq!(s.focused_window(), Some(term));
    assert_eq!(s.z_stack_siblings(term), vec![term, chat, notes]);
    s.dispatch(WmAction::CycleZStack { forward: false });
    assert_eq!(s.focused_window(), Some(notes));
    assert_eq!(s.z_stack_siblings(term), vec![notes, term, chat]);

    // PromoteZStackLayer brings chat directly to front and focuses it.
    s.dispatch(WmAction::PromoteZStackLayer(chat));
    assert_eq!(s.focused_window(), Some(chat));
    assert_eq!(s.z_stack_siblings(term), vec![chat, notes, term]);

    // SwapZStackLayer reorders [chat, notes, term] -> [notes, chat, term] and focuses notes.
    s.dispatch(WmAction::SwapZStackLayer { forward: true });
    assert_eq!(s.focused_window(), Some(notes));
    assert_eq!(s.z_stack_siblings(term), vec![notes, chat, term]);

    // Close notes so we test clean 2-layer ToggleZStackPopOut round-trips [term, chat].
    s.dispatch(WmAction::CloseWindow(notes));
    assert_eq!(s.focused_window(), Some(chat));
    assert_eq!(s.z_stack_siblings(term), vec![chat, term]);

    // Case A: companion (chat, z_stack_home = Some(term)) is IN FRONT -> pops chat out to the
    // right keeping term anchored on the left, focused on chat!
    s.dispatch(WmAction::ToggleZStackPopOut);
    assert_eq!(s.focused_window(), Some(chat));
    assert_eq!(save_strip_columns(&s, w0).len(), 2);
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![term, chat]);
    assert!(s.windows[&term].local_rect.x < s.windows[&chat].local_rect.x);
    assert_eq!(s.windows[&chat].z_stack_home, Some(term));
    assert_eq!(s.z_stack_depth_of(chat), 0);

    // Second ToggleZStackPopOut while focused on popped-out chat tucks chat back behind term
    // and focuses term (restoring 100% column width)!
    s.dispatch(WmAction::ToggleZStackPopOut);
    assert_eq!(s.focused_window(), Some(term));
    assert_eq!(save_strip_columns(&s, w0).len(), 1);
    assert_eq!(s.z_stack_siblings(term), vec![term, chat]);
    close(
        s.windows[&term].bounds.width,
        s.working_area(o).width - 2.0 * s.pad,
    );

    // Case B: root (term) is IN FRONT -> pops back[0] (chat) out to the right, sets z_stack_home,
    // focuses chat; pressing ToggleZStackPopOut again tucks it right back in!
    s.dispatch(WmAction::ToggleZStackPopOut);
    assert_eq!(s.focused_window(), Some(chat));
    assert_eq!(save_strip_columns(&s, w0).len(), 2);
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![term, chat]);
    assert_eq!(s.windows[&chat].z_stack_home, Some(term));
    s.dispatch(WmAction::ToggleZStackPopOut);
    assert_eq!(s.focused_window(), Some(term));
    assert_eq!(save_strip_columns(&s, w0).len(), 1);
    assert_eq!(s.z_stack_siblings(term), vec![term, chat]);

    // AttachToZStack: attach an independent column pane into term's stack.
    let extra = open(&mut s, 13);
    assert_eq!(s.focused_window(), Some(extra));
    assert_eq!(save_strip_columns(&s, w0).len(), 2);
    s.dispatch(WmAction::AttachToZStack {
        target: term,
        layer: extra,
    });
    assert_eq!(save_strip_columns(&s, w0).len(), 1);
    assert_eq!(s.z_stack_siblings(term), vec![term, chat, extra]);
    assert_eq!(s.windows[&extra].z_stack_home, Some(term));
    // Focus moved off hidden back layer `extra` onto front layer `term`.
    assert_eq!(s.focused_window(), Some(term));

    // PromoteZStackLayer on an inactive workspace promotes without stealing focus from active ws.
    let w1 = s.create_workspace(o, "two").unwrap();
    assert!(s.switch_workspace(w1));
    let other = open(&mut s, 14);
    assert_eq!(s.focused_window(), Some(other));
    s.dispatch(WmAction::PromoteZStackLayer(chat));
    assert_eq!(s.z_stack_front_of(term), Some(chat));
    assert_eq!(s.focused_window(), Some(other));
}

#[test]
fn z_stack_projection_switch_fans_out_compresses_and_3d_raycast_promotes_back_layer() {
    let (mut s, o, _w0) = wm();
    let term = open(&mut s, 10);
    let chat = s
        .open_window_in_z_stack(term, WindowSpec::new(SurfaceId(11), "chat", "chat"), false)
        .unwrap();
    let logs = s
        .open_window_in_z_stack(term, WindowSpec::new(SurfaceId(12), "logs", "logs"), false)
        .unwrap();

    // Flat (Ortho): back layers hidden at origin.z with non-zero z_stack_depth.
    assert_eq!(s.projection, CameraProjection::Ortho);
    assert!(s.windows[&term].visible);
    assert!(!s.windows[&chat].visible);
    assert!(!s.windows[&logs].visible);
    assert_eq!(s.windows[&term].z_stack_depth, 0);
    assert_eq!(s.windows[&chat].z_stack_depth, 1);
    assert_eq!(s.windows[&logs].z_stack_depth, 2);
    close(s.windows[&chat].pose.translation.z, 0.0);
    close(s.windows[&logs].pose.translation.z, 0.0);

    // Switching to Perspective immediately relayouts & fans back layers out at -k * z_stack_step!
    s.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    let step = s.z_stack_step;
    assert!(s.windows[&term].visible);
    assert!(s.windows[&chat].visible);
    assert!(s.windows[&logs].visible);
    close(s.windows[&term].pose.translation.z, 0.0);
    close(s.windows[&chat].pose.translation.z, -step);
    close(s.windows[&logs].pose.translation.z, -2.0 * step);

    // Straight-on ray through pane center hits front layer `term`.
    let w_pose = s.windows[&term].pose.translation;
    let w_bounds = s.windows[&term].bounds;
    let center_ray = Ray3D::new(
        w_pose + Vec3::new(w_bounds.width * 0.5, -w_bounds.height * 0.5, 200.0),
        Vec3::NEG_Z,
    );
    assert_eq!(
        s.hit_test_ray(o, center_ray).target,
        HitTarget::Window(term)
    );

    // Oblique 3D ray that passes outside `term`'s right edge at z=0 but intersects `chat` at z=-step!
    let target_on_chat =
        s.windows[&chat].pose.translation + Vec3::new(w_bounds.width - 10.0, -100.0, 0.0);
    let ray_origin = Vec3::new(w_pose.x + w_bounds.width + 40.0, target_on_chat.y, 100.0);
    let oblique_ray = Ray3D::new(ray_origin, (target_on_chat - ray_origin).normalize());
    let hit = s.hit_test_ray(o, oblique_ray);
    assert_eq!(hit.target, HitTarget::Window(chat));

    // Clicking the raycast-hit back layer via FocusWindow promotes it to front!
    s.dispatch(WmAction::FocusWindow(chat));
    assert_eq!(s.focused_window(), Some(chat));
    assert_eq!(s.z_stack_siblings(chat), vec![chat, term, logs]);
    assert_eq!(s.windows[&chat].z_stack_depth, 0);
    assert_eq!(s.windows[&term].z_stack_depth, 1);
    assert_eq!(s.windows[&logs].z_stack_depth, 2);
    close(s.windows[&chat].pose.translation.z, 0.0);
    close(s.windows[&term].pose.translation.z, -step);
    close(s.windows[&logs].pose.translation.z, -2.0 * step);

    // Switching back to Ortho immediately re-compresses back layers to hidden at z = 0.
    s.dispatch(WmAction::SetProjection(CameraProjection::Ortho));
    assert!(s.windows[&chat].visible);
    assert!(!s.windows[&term].visible);
    assert!(!s.windows[&logs].visible);
    close(s.windows[&term].pose.translation.z, 0.0);
    close(s.windows[&logs].pose.translation.z, 0.0);
}

#[test]
fn z_stack_move_dir_close_float_and_focus_dir_geometric_invariants() {
    let (mut s, o, w0) = wm();
    let a = open(&mut s, 10);
    let a_chat = s
        .open_window_in_z_stack(a, WindowSpec::new(SurfaceId(11), "a_chat", "chat"), false)
        .unwrap();
    let b = open(&mut s, 12);

    // MoveDir within workspace moves the ENTIRE Z-stack slot [a, a_chat] together!
    s.dispatch(WmAction::FocusWindow(a));
    s.dispatch(WmAction::MoveDir(Direction::Right));
    assert_eq!(s.workspaces[&w0].layout.windows(), vec![b, a, a_chat]);
    assert_eq!(s.z_stack_siblings(a), vec![a, a_chat]);

    // MoveDir across workspaces moves [a, a_chat] together as one slot!
    let w1 = s.create_workspace(o, "ws2").unwrap();
    s.dispatch(WmAction::MoveDir(Direction::Down));
    assert_eq!(s.active_workspace(), Some(w1));
    assert_eq!(s.window_workspace.get(&a), Some(&w1));
    assert_eq!(s.window_workspace.get(&a_chat), Some(&w1));
    assert_eq!(s.z_stack_siblings(a), vec![a, a_chat]);

    // Switch back to w1, add a sibling column c, then verify CloseWindow on front promotes back[0]
    // without destroying the column and clears z_stack_home!
    let c = open(&mut s, 13);
    s.dispatch(WmAction::FocusWindow(a));
    let a_width_before = s.windows[&a].bounds.width;
    let c_width_before = s.windows[&c].bounds.width;
    // Also pop out a second companion d whose z_stack_home == Some(a) to verify dangling cleanup.
    let d = s
        .open_window_in_z_stack(a, WindowSpec::new(SurfaceId(14), "d", "chat"), false)
        .unwrap();
    assert_eq!(s.windows[&d].z_stack_home, Some(a));
    assert_eq!(s.windows[&a_chat].z_stack_home, Some(a));

    s.dispatch(WmAction::CloseWindow(a));
    assert_eq!(s.focused_window(), Some(a_chat));
    assert_eq!(save_strip_columns(&s, w1).len(), 2);
    assert_eq!(s.z_stack_siblings(a_chat), vec![a_chat, d]);
    close(s.windows[&a_chat].bounds.width, a_width_before);
    close(s.windows[&c].bounds.width, c_width_before);
    assert_eq!(s.windows[&a_chat].z_stack_home, None);
    assert_eq!(s.windows[&d].z_stack_home, None);

    // ToggleFloating pops ONLY the focused layer out (leaving `d` in the tiled slot!) and clears depth.
    s.dispatch(WmAction::ToggleFloating);
    assert!(s.is_floating_window(a_chat));
    assert_eq!(s.windows[&a_chat].z_stack_depth, 0);
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![d, c]);
    assert_eq!(s.z_stack_depth_of(d), 0);

    // focus_dir_geometric in 3D mode with a visible float skips back layers (z_stack_depth > 0)!
    let d_back = s
        .open_window_in_z_stack(d, WindowSpec::new(SurfaceId(15), "d_back", "chat"), false)
        .unwrap();
    s.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    assert!(s.windows[&d_back].visible);
    assert_eq!(s.windows[&d_back].z_stack_depth, 1);

    // Center the float over `d` and verify concentric & directional FocusDir never dip into `d_back`!
    let d_rect = s.windows[&d].local_rect;
    s.dispatch(WmAction::ResizeFloating {
        window: a_chat,
        x: d_rect.x + 20.0,
        y: d_rect.y + 20.0,
        width: (d_rect.width - 40.0).max(200.0),
        height: (d_rect.height - 40.0).max(200.0),
    });
    s.dispatch(WmAction::FocusWindow(d));
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_ne!(s.focused_window(), Some(d_back));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_ne!(s.focused_window(), Some(d_back));
    s.dispatch(WmAction::FocusWindow(a_chat));
    s.dispatch(WmAction::FocusDir(Direction::Left));
    assert_eq!(s.focused_window(), Some(d));
    assert_ne!(s.focused_window(), Some(d_back));
}

#[test]
fn z_stack_move_to_output_drop_window_3layer_popout_and_fullscreen_invariants() {
    let mut s = WmState::new();
    let (out1, ws1) = s.add_output("out-1", (1280.0, 800.0), 1.0);
    let (out2, ws2) = s.add_output("out-2", (1280.0, 800.0), 1.0);
    s.dispatch(WmAction::FocusOutput(out1));

    let a = open(&mut s, 100);
    let b = s
        .open_window_in_z_stack(a, WindowSpec::new(SurfaceId(101), "b", "chat"), false)
        .unwrap();
    let c = s
        .open_window_in_z_stack(a, WindowSpec::new(SurfaceId(102), "c", "diff"), false)
        .unwrap();
    assert_eq!(s.z_stack_siblings(a), vec![a, b, c]);

    // L1: 3-layer stack `[b, c, a]` with `b.z_stack_home == Some(a)`: popping `b` promotes `a`
    // in the left slot, and toggling back restores `b` right behind `a` so toggle is idempotent.
    s.dispatch(WmAction::CycleZStack { forward: true });
    assert_eq!(s.z_stack_siblings(b), vec![b, c, a]);
    s.dispatch(WmAction::ToggleZStackPopOut);
    assert_eq!(s.focused_window(), Some(b));
    assert_eq!(s.z_stack_siblings(a), vec![a, c]);
    assert_eq!(s.windows[&b].z_stack_home, Some(a));
    s.dispatch(WmAction::ToggleZStackPopOut);
    assert_eq!(s.focused_window(), Some(a));
    assert_eq!(s.z_stack_siblings(a), vec![a, b, c]);

    // Fullscreen follows the active layer inside the Z-stack on CycleZStack / PromoteZStackLayer.
    s.dispatch(WmAction::ToggleFullscreen);
    assert!(s.windows[&a].flags.fullscreen);
    assert_eq!(s.workspaces[&ws1].fullscreen_window, Some(a));
    s.dispatch(WmAction::CycleZStack { forward: true });
    assert_eq!(s.focused_window(), Some(b));
    assert!(!s.windows[&a].flags.fullscreen);
    assert!(s.windows[&b].flags.fullscreen);
    assert_eq!(s.workspaces[&ws1].fullscreen_window, Some(b));
    s.dispatch(WmAction::PromoteZStackLayer(a));
    assert!(s.windows[&a].flags.fullscreen);
    assert!(!s.windows[&b].flags.fullscreen);
    s.dispatch(WmAction::ToggleFullscreen);
    assert!(!s.windows[&a].flags.fullscreen);

    // M2: DropWindow carries the entire Z-stack slot intact (both within and across workspaces).
    let sibling = open(&mut s, 103);
    s.dispatch(WmAction::DropWindow {
        window: a,
        workspace: ws1,
        local_x: 1240.0,
        local_y: 400.0,
    });
    assert_eq!(s.z_stack_siblings(a), vec![a, b, c]);
    assert_eq!(s.workspace_of(b), Some(ws1));
    assert_eq!(s.workspace_of(c), Some(ws1));
    assert_eq!(s.z_stack_siblings(sibling), vec![sibling]);

    // M1: MoveWindowToOutput carries the entire Z-stack slot intact to `out2`.
    s.dispatch(WmAction::MoveWindowToOutput {
        window: a,
        output: out2,
    });
    assert_eq!(s.workspace_of(a), Some(ws2));
    assert_eq!(s.workspace_of(b), Some(ws2));
    assert_eq!(s.workspace_of(c), Some(ws2));
    assert_eq!(s.z_stack_siblings(a), vec![a, b, c]);
    assert!(!s.workspaces[&ws1].layout.windows().contains(&a));
    assert!(!s.workspaces[&ws1].layout.windows().contains(&b));
    assert!(!s.workspaces[&ws1].layout.windows().contains(&c));
}

#[test]
fn is_inactive_tab_tracks_tabbed_columns_across_active_and_inactive_workspaces() {
    let mut s = WmState::new();
    let (out, ws1) = s.add_output("out-1", (1280.0, 800.0), 1.0);
    let a = open(&mut s, 200);
    let b = open(&mut s, 201);
    let c = open(&mut s, 202);
    // Stack b and c into a's column, leaving them non-tabbed first.
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    s.dispatch(WmAction::FocusWindow(c));
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    assert!(!s.is_inactive_tab(a));
    assert!(!s.is_inactive_tab(b));
    assert!(!s.is_inactive_tab(c));

    // Toggle tabbed mode with `b` active: `a` and `c` become inactive tabs, `b` is active.
    s.dispatch(WmAction::FocusWindow(b));
    s.dispatch(WmAction::ToggleTabbed);
    assert!(s.is_inactive_tab(a));
    assert!(!s.is_inactive_tab(b));
    assert!(s.is_inactive_tab(c));

    // Switching away to workspace 2 preserves each tab's active/inactive status on ws1.
    s.dispatch(WmAction::CreateWorkspace {
        output: out,
        name: "ws2".into(),
    });
    let ws2 = s.active_workspace().unwrap();
    assert_ne!(ws1, ws2);
    let lone = open(&mut s, 203);
    assert!(!s.is_inactive_tab(lone));
    assert!(s.is_inactive_tab(a));
    assert!(!s.is_inactive_tab(b));
    assert!(s.is_inactive_tab(c));
}
