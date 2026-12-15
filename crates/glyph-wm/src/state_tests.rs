//! `WmState` actions end to end: focus and moves across workspaces, dynamic workspaces,
//! fullscreen over struts, floating, layer-shell exclusive zones, picking (tilted slabs
//! included), configures, view easing, and the v1 store.
use glam::Quat;

use super::*;
use crate::layer::{KeyboardInteractivity, LayerAnchor, LayerZ};
use crate::layout::{LayoutEngine, Side};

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
    // The first workspace is in use, so an empty one trails it.
    let list = workspaces(&s, o);
    assert_eq!(list.len(), 2);
    assert_eq!(list[0], w1);
    assert!(s.workspaces[&list[1]].is_empty());
}

#[test]
fn a_window_opened_on_an_inactive_workspace_does_not_take_the_focus() {
    let (mut s, o, _) = wm();
    let a = open(&mut s, 10);
    let below = workspaces(&s, o)[1];
    let mut spec = WindowSpec::new(SurfaceId(11), "b", "test");
    spec.workspace = Some(below);
    let b = s.open_window(spec).unwrap();
    assert_eq!(s.focused_window(), Some(a));
    assert_eq!(ws_of(&s, b), below);
    assert_eq!(workspaces(&s, o).len(), 3, "a new trailing empty");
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
    let list = workspaces(&s, o);
    assert_eq!(list.len(), 3);
    assert_eq!(list[1], notes, "before the trailing empty");
    // Unnamed: switch to the trailing empty one and away again; it stays last.
    s.dispatch(WmAction::SwitchWorkspaceIndex(2));
    s.dispatch(WmAction::SwitchWorkspace(w1));
    assert_eq!(workspaces(&s, o).len(), 3, "named notes kept, one trailing");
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
    let c = open(&mut s, 12);
    // c's column (1000..1485) needs the view at 1485 + 10 - 1000.
    close(s.workspaces[&w1].target_view_offset, 495.0);
    assert!(s.tick(1.0 / 60.0), "still easing");
    settle(&mut s);
    close(s.workspaces[&w1].view_offset, 495.0);
    // In default `CameraPan`, tiled window `c` stays at its fixed world X (`1000.0`).
    close(s.windows[&c].pose.translation.x, 1000.0);
    // Switching to `RowSlide` slides `c` left by `view_offset` (`1000.0 - 495.0`).
    let mut rs_cfg = s.config();
    rs_cfg.navigation_mode = NavigationMode::RowSlide;
    s.apply_config(rs_cfg).expect("RowSlide");
    close(s.windows[&c].pose.translation.x, 1000.0 - 495.0);
    let mut cp_cfg = s.config();
    cp_cfg.navigation_mode = NavigationMode::CameraPan;
    s.apply_config(cp_cfg).expect("CameraPan");
    s.drain_effects();
    s.dispatch(WmAction::FocusFirst);
    assert_eq!(s.focused_window(), Some(a));
    close(s.workspaces[&w1].target_view_offset, 0.0);
    s.dispatch(WmAction::FocusDir(Direction::Right));
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.focused_window(), Some(c));
    s.dispatch(WmAction::FocusDir(Direction::Right));
    assert_eq!(s.focused_window(), Some(c), "stops at the end");
    let fx = s.drain_effects();
    assert!(fx.contains(&WmEffect::Damage { output: o }));
    // Easing re-places windows without configuring them.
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
    assert_eq!(workspaces(&s, o)[1], w2);
    assert_eq!(s.active_workspace(), Some(w2));
    assert_eq!(s.focused_window(), Some(b));
    assert_eq!(s.workspaces[&w1].layout.windows(), vec![a]);
    assert_eq!(workspaces(&s, o).len(), 3, "a new trailing empty");
    // Up brings it back; the emptied workspace is no longer last-and-active, so it goes.
    s.dispatch(WmAction::MoveDir(Direction::Up));
    assert_eq!(ws_of(&s, b), w1);
    assert_eq!(workspaces(&s, o).len(), 2);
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
    // b left a's column for one of its own, and fills the whole output from y = 0.
    let ws = &s.workspaces[&w1];
    assert_eq!(ws.fullscreen_window, Some(b));
    assert_eq!(ws.saved_view_offset, Some(saved));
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
    close(s.windows[&b].bounds.height, 600.0 - 30.0 - 20.0);
}

#[test]
fn closing_a_fullscreen_window_clears_the_slot() {
    let (mut s, _, w1) = wm();
    open(&mut s, 10);
    let b = open(&mut s, 11);
    s.dispatch(WmAction::ToggleFullscreen);
    s.dispatch(WmAction::CloseWindow(b));
    assert_eq!(s.workspaces[&w1].fullscreen_window, None);
    assert_eq!(s.workspaces[&w1].saved_view_offset, None);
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
    s.seat.pointer_hover = Some(HitTarget::Window(n));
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
    assert_eq!(s.seat.pointer_hover, None);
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
    assert_eq!(s.seat.keyboard_layer, Some(bar));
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
    assert_eq!(s.seat.keyboard_layer, None);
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
    // Where no window is, the wallpaper.
    let p = Vec2::new(800.0, 300.0);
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
    close(s.windows[&a].bounds.width, 985.0);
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
    // Drop b onto the trailing empty workspace: it moves there and that becomes active.
    let below = workspaces(&s, o)[1];
    s.dispatch(WmAction::DropWindow {
        window: b,
        workspace: below,
        local_x: 0.0,
        local_y: 0.0,
    });
    assert_eq!(ws_of(&s, b), below);
    assert_eq!(s.active_workspace(), Some(below));
    assert_eq!(s.focused_window(), Some(b));
    assert_eq!(workspaces(&s, o).len(), 3);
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
    s.apply_config(rs_cfg).expect("apply RowSlide");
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
    s.apply_config(cp_cfg).expect("restore CameraPan");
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
    // tabbed column of [la, lb], and width preset.
    let active_ws = dst.active_workspace().unwrap();
    assert_eq!(dst.workspaces[&active_ws].tags["role"], "code");
    close(dst.workspaces[&active_ws].view_offset, 0.0);
    close(dst.workspaces[&active_ws].target_view_offset, 0.0);
    assert_eq!(dst.tab_siblings(lb), vec![la, lb]);
    close(dst.windows[&lb].bounds.width, expected_tab_width);
    assert!(dst.windows[&lb].visible && !dst.windows[&la].visible);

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
    assert!(ws.saved_view_offset.is_some());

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
fn apply_config_relayouts_strip_and_rejects_out_of_bounds_values() {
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
    s.apply_config(updated.clone()).expect("valid WmConfig");
    assert_eq!(s.config(), updated);
    assert_ne!(s.windows[&b].pose.translation.x, old_b_x);
    let fx = s.drain_effects();
    let cfgs = configures(&fx);
    assert!(cfgs.contains(&a) && cfgs.contains(&b));

    // Reject negative, non-finite, and absurdly large values without mutating live config.
    for bad in [
        WmConfig {
            gap: -1.0,
            ..updated.clone()
        },
        WmConfig {
            gap: 3.0e38,
            ..updated.clone()
        },
        WmConfig {
            pad: 2.0e5,
            ..updated.clone()
        },
        WmConfig {
            workspace_y_spacing: 2.0e5,
            ..updated.clone()
        },
        WmConfig {
            view_ease_rate: 0.0,
            ..updated.clone()
        },
        WmConfig {
            view_ease_rate: 1.0e5,
            ..updated.clone()
        },
        WmConfig {
            pad: f32::NAN,
            ..updated.clone()
        },
    ] {
        assert!(s.apply_config(bad).is_err());
        assert_eq!(s.config(), updated);
    }
}

#[test]
fn snap_views_and_force_reconfigure_all_update_every_window() {
    let (mut s, _, w1) = wm();
    let a = open(&mut s, 10);
    let b = open(&mut s, 11);
    let c = open(&mut s, 12);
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
