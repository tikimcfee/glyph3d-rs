use std::collections::HashMap;
use std::time::{Duration, Instant};

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::UiDrawList;
use glyph_wm::state::{FLOAT_MIN_HEIGHT, FLOAT_MIN_WIDTH};
use glyph_wm::{
    CameraProjection, GutterOrientation, NavigationMode, OutputId, Rect2D, WindowId, WmAction,
    WmState, WorkspaceId,
};

use crate::StageModKey;
use glyph_ui::{build_title_bar, ThemeTokens, TitleBarModel};
use glyph_wm::{SurfaceId, WindowSpec};

use super::*;
use crate::screens::default_camera_for_viewport;

const VP: (f32, f32) = (1600.0, 1000.0);
const TB_H: f32 = 24.0;

fn close(a: f32, b: f32) {
    assert!((a - b).abs() < 0.5, "{a} != {b}");
}

fn setup_wm() -> (
    WmState,
    OutputId,
    WorkspaceId,
    StageCamera,
    WindowId,
    WindowId,
) {
    let mut wm = WmState::new();
    let (out_id, ws_id) = wm.add_output("out-1", VP, 1.0);
    let w1 = wm
        .open_window(WindowSpec::new(SurfaceId(1), "w1", "term"))
        .unwrap();
    let w2 = wm
        .open_window(WindowSpec::new(SurfaceId(2), "w2", "term"))
        .unwrap();
    let cam = default_camera_for_viewport(VP);
    (wm, out_id, ws_id, cam, w1, w2)
}

fn apply(wm: &mut WmState, ev: &DragEvent) {
    for act in &ev.actions {
        wm.dispatch(act.clone());
    }
}

#[test]
fn tiled_titlebar_deadzone_tile_reorder_drag_hint_and_drop() {
    let (mut wm, out_id, ws_id, cam, w1, w2) = setup_wm();
    let mut drag = DragController::new();
    let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

    // Press on w2's titlebar.
    let p2 = wm.windows[&w2].pose.translation;
    let b2 = wm.windows[&w2].bounds;
    let start = Vec2::new(p2.x + b2.width * 0.5, -p2.y + 10.0);
    let ev_press = drag.on_mouse_press(
        out_id,
        start,
        VP,
        &cam,
        &wm,
        &[],
        &empty_tbs,
        TB_H,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(ev_press.consumed);
    assert!(drag.is_active());
    assert_eq!(drag.active_window(), None, "still inside deadzone");
    assert!(drag.drag_hint_for_output(out_id, &wm).is_none());

    // Move < DRAG_DEADZONE_PX: stays pending, no drag_hint yet.
    let ev_small = drag.on_mouse_move(out_id, start + Vec2::new(3.0, 0.0), VP, &cam, &wm);
    assert!(ev_small.consumed);
    assert!(drag.drag_hint_for_output(out_id, &wm).is_none());

    // Move over w1's left edge (> DRAG_DEADZONE_PX): promotes to TileReorder with live drag_hint!
    let p1 = wm.windows[&w1].pose.translation;
    let drop_target = Vec2::new(p1.x + 12.0, -p1.y + 200.0);
    let ev_move = drag.on_mouse_move(out_id, drop_target, VP, &cam, &wm);
    assert!(ev_move.consumed);
    assert_eq!(ev_move.cursor, DragCursorHint::Grabbing);
    assert_eq!(drag.active_window(), Some(w2));
    let hint = drag
        .drag_hint_for_output(out_id, &wm)
        .expect("live world drag hint");
    assert!(hint.width > 0.0 && hint.height > 0.0);

    // Release emits DropWindow and moves w2 to the left of w1.
    let ev_rel = drag.on_mouse_release(out_id, drop_target, VP, &cam, &wm, MouseButton::Left);
    assert!(ev_rel.consumed);
    assert!(!drag.is_active());
    assert!(drag.drag_hint_for_output(out_id, &wm).is_none());
    assert!(matches!(
        ev_rel.actions.as_slice(),
        [WmAction::DropWindow { window, workspace, .. }] if *window == w2 && *workspace == ws_id
    ));
    apply(&mut wm, &ev_rel);
    assert_eq!(wm.workspaces[&ws_id].layout.windows(), vec![w2, w1]);
}

#[test]
fn titlebar_close_and_tab_buttons_are_not_consumed_by_drag() {
    let (wm, out_id, _, cam, w1, _) = setup_wm();
    let theme = ThemeTokens::default();
    let w1_bounds = wm.windows[&w1].bounds;
    let w1_pose = wm.windows[&w1].pose;
    let tb = build_title_bar(
        &TitleBarModel {
            window_id: w1.0,
            title: "w1".to_owned(),
            app_id: "term".to_owned(),
            focused: true,
            urgent: false,
            tabs: vec![],
            status_badge: None,
            leading_inset: 0.0,
            ..TitleBarModel::default()
        },
        w1_bounds.width,
        &theme,
    );
    let close_hb = tb
        .hit_boxes
        .iter()
        .find(|hb| hb.id == format!("close:{}", w1.0))
        .expect("close button hitbox");
    let close_screen = Vec2::new(
        w1_pose.translation.x + close_hb.rect[0] + close_hb.rect[2] * 0.5,
        -w1_pose.translation.y + close_hb.rect[1] + close_hb.rect[3] * 0.5,
    );
    let mut tbs = HashMap::new();
    tbs.insert(w1, tb);

    let mut drag = DragController::new();
    let ev = drag.on_mouse_press(
        out_id,
        close_screen,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        theme.titlebar_height,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(!ev.consumed);
    assert!(!drag.is_active());
}

#[test]
fn floating_titlebar_and_mod_left_move_and_cancel() {
    let (mut wm, out_id, _, cam, _, w2) = setup_wm();
    wm.dispatch(WmAction::ToggleFloating);
    wm.dispatch(WmAction::ResizeFloating {
        window: w2,
        x: 300.0,
        y: 200.0,
        width: 400.0,
        height: 300.0,
    });
    let mut drag = DragController::new();
    let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

    // Titlebar move (well away from 8px edges).
    let start = Vec2::new(500.0, 214.0);
    let ev_p = drag.on_mouse_press(
        out_id,
        start,
        VP,
        &cam,
        &wm,
        &[],
        &empty_tbs,
        TB_H,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(ev_p.consumed);
    assert_eq!(ev_p.actions, vec![WmAction::RaiseFloating(w2)]);
    assert_eq!(drag.active_window(), Some(w2));
    apply(&mut wm, &ev_p);

    let ev_m = drag.on_mouse_move(out_id, start + Vec2::new(75.0, -40.0), VP, &cam, &wm);
    assert!(ev_m.consumed);
    apply(&mut wm, &ev_m);
    let r = wm.floating_rect(w2).unwrap();
    close(r.x, 375.0);
    close(r.y, 160.0);

    // Cancel clears active drag immediately.
    drag.cancel();
    assert!(!drag.is_active());
    assert_eq!(drag.active_window(), None);

    // Mod+Left anywhere in the interior also moves the floating window.
    let center = Vec2::new(r.x + 200.0, r.y + 150.0);
    let mods = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    let ev_mp = drag.on_mouse_press(
        out_id,
        center,
        VP,
        &cam,
        &wm,
        &[],
        &empty_tbs,
        TB_H,
        MouseButton::Left,
        mods,
        StageModKey::Super,
    );
    assert!(ev_mp.consumed);
    assert_eq!(ev_mp.actions, vec![WmAction::RaiseFloating(w2)]);
    let ev_mm = drag.on_mouse_move(out_id, center + Vec2::new(25.0, 30.0), VP, &cam, &wm);
    apply(&mut wm, &ev_mm);
    let r2 = wm.floating_rect(w2).unwrap();
    close(r2.x, 400.0);
    close(r2.y, 190.0);
    let ev_rel = drag.on_mouse_release(
        out_id,
        center + Vec2::new(25.0, 30.0),
        VP,
        &cam,
        &wm,
        MouseButton::Left,
    );
    assert!(ev_rel.consumed);
    assert!(!drag.is_active());
}

#[test]
fn all_eight_floating_resize_edges_anchor_opposite_edge_and_update_hover_cursor() {
    let (mut wm, out_id, _, cam, _, w2) = setup_wm();
    wm.dispatch(WmAction::ToggleFloating);
    let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

    let base = Rect2D::new(400.0, 300.0, 400.0, 300.0);
    let cases: [(ResizeEdge, Vec2, Vec2, DragCursorHint); 8] = [
        (
            ResizeEdge::N,
            Vec2::new(base.x + 200.0, base.y + 3.0),
            Vec2::new(0.0, -50.0),
            DragCursorHint::ResizeNS,
        ),
        (
            ResizeEdge::S,
            Vec2::new(base.x + 200.0, base.bottom() - 3.0),
            Vec2::new(0.0, 50.0),
            DragCursorHint::ResizeNS,
        ),
        (
            ResizeEdge::E,
            Vec2::new(base.right() - 3.0, base.y + 150.0),
            Vec2::new(60.0, 0.0),
            DragCursorHint::ResizeEW,
        ),
        (
            ResizeEdge::W,
            Vec2::new(base.x + 3.0, base.y + 150.0),
            Vec2::new(-60.0, 0.0),
            DragCursorHint::ResizeEW,
        ),
        (
            ResizeEdge::NE,
            Vec2::new(base.right() - 3.0, base.y + 3.0),
            Vec2::new(40.0, -30.0),
            DragCursorHint::ResizeNESW,
        ),
        (
            ResizeEdge::NW,
            Vec2::new(base.x + 3.0, base.y + 3.0),
            Vec2::new(-40.0, -30.0),
            DragCursorHint::ResizeNWSE,
        ),
        (
            ResizeEdge::SE,
            Vec2::new(base.right() - 3.0, base.bottom() - 3.0),
            Vec2::new(40.0, 30.0),
            DragCursorHint::ResizeNWSE,
        ),
        (
            ResizeEdge::SW,
            Vec2::new(base.x + 3.0, base.bottom() - 3.0),
            Vec2::new(-40.0, 30.0),
            DragCursorHint::ResizeNESW,
        ),
    ];

    for (edge, grab_pt, delta, want_cursor) in cases {
        wm.dispatch(WmAction::ResizeFloating {
            window: w2,
            x: base.x,
            y: base.y,
            width: base.width,
            height: base.height,
        });

        let mut drag = DragController::new();
        assert_eq!(
            drag.hover_cursor(out_id, grab_pt, VP, &cam, &wm, &[], &empty_tbs, TB_H),
            want_cursor,
            "hover cursor for {edge:?}"
        );
        // Verify winit cursor mapping never panics and matches expected variant.
        let _ = want_cursor.to_winit_cursor();

        let ev_p = drag.on_mouse_press(
            out_id,
            grab_pt,
            VP,
            &cam,
            &wm,
            &[],
            &empty_tbs,
            TB_H,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(ev_p.consumed);
        assert_eq!(ev_p.cursor, want_cursor);
        assert_eq!(
            ev_p.actions,
            vec![
                WmAction::RaiseFloating(w2),
                WmAction::BeginResizeFloating(w2),
            ]
        );
        apply(&mut wm, &ev_p);
        assert!(wm.windows[&w2].flags.resizing);

        let ev_m = drag.on_mouse_move(out_id, grab_pt + delta, VP, &cam, &wm);
        apply(&mut wm, &ev_m);
        let grown = wm.floating_rect(w2).unwrap();

        // Verify opposite edges stay strictly anchored!
        if edge.has_west() {
            close(grown.right(), base.right());
            close(grown.width, base.width - delta.x);
        } else if edge.has_east() {
            close(grown.x, base.x);
            close(grown.width, base.width + delta.x);
        } else {
            close(grown.x, base.x);
            close(grown.width, base.width);
        }
        if edge.has_north() {
            close(grown.bottom(), base.bottom());
            close(grown.height, base.height - delta.y);
        } else if edge.has_south() {
            close(grown.y, base.y);
            close(grown.height, base.height + delta.y);
        } else {
            close(grown.y, base.y);
            close(grown.height, base.height);
        }

        // Over-shrinking West/North past min size must still pin opposite right/bottom edge!
        if edge.has_west() || edge.has_north() {
            let over_shrink = Vec2::new(
                if edge.has_west() { 2000.0 } else { 0.0 },
                if edge.has_north() { 2000.0 } else { 0.0 },
            );
            let ev_min = drag.on_mouse_move(out_id, grab_pt + over_shrink, VP, &cam, &wm);
            apply(&mut wm, &ev_min);
            let clamped = wm.floating_rect(w2).unwrap();
            if edge.has_west() {
                close(clamped.width, FLOAT_MIN_WIDTH);
                close(clamped.right(), base.right());
            }
            if edge.has_north() {
                close(clamped.height, FLOAT_MIN_HEIGHT);
                close(clamped.bottom(), base.bottom());
            }
        }

        let ev_rel = drag.on_mouse_release(out_id, grab_pt, VP, &cam, &wm, MouseButton::Left);
        assert_eq!(ev_rel.actions, vec![WmAction::EndResizeDrag]);
        apply(&mut wm, &ev_rel);
        assert!(!wm.windows[&w2].flags.resizing);
        assert!(!drag.is_active());
    }
}

#[test]
fn mod_right_press_resizes_floating_and_clear_window_cancels() {
    let (mut wm, out_id, _, cam, _, w2) = setup_wm();
    wm.dispatch(WmAction::ToggleFloating);
    wm.dispatch(WmAction::ResizeFloating {
        window: w2,
        x: 300.0,
        y: 200.0,
        width: 400.0,
        height: 300.0,
    });
    let mut drag = DragController::new();
    let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let mods = Modifiers {
        ctrl: true,
        alt: true,
        ..Modifiers::default()
    };
    let center = Vec2::new(500.0, 350.0);
    let ev_p = drag.on_mouse_press(
        out_id,
        center,
        VP,
        &cam,
        &wm,
        &[],
        &empty_tbs,
        TB_H,
        MouseButton::Right,
        mods,
        StageModKey::CtrlAlt,
    );
    assert!(ev_p.consumed);
    assert_eq!(ev_p.cursor, DragCursorHint::ResizeNWSE);
    let ev_m = drag.on_mouse_move(out_id, center + Vec2::new(50.0, 40.0), VP, &cam, &wm);
    apply(&mut wm, &ev_m);
    let r = wm.floating_rect(w2).unwrap();
    close(r.width, 450.0);
    close(r.height, 340.0);

    drag.clear_window(w2);
    assert!(!drag.is_active());
}

#[test]
fn non_drag_button_release_passes_through_and_north_resize_clamps_to_working_area() {
    let (mut wm, out_id, _, cam, _, w2) = setup_wm();
    // Install a 28px top bar so working_area.y == 28.0.
    wm.dispatch(WmAction::AddLayerSurface {
        output: out_id,
        surface: SurfaceId(999),
        layer: glyph_wm::LayerZ::Top,
        anchor: glyph_wm::LayerAnchor::TOP_BAR,
        size: (0.0, 28.0),
        margin: [0.0; 4],
        exclusive_zone: 28.0,
        keyboard: glyph_wm::KeyboardInteractivity::None,
    });
    wm.dispatch(WmAction::ToggleFloating);
    let base = Rect2D::new(300.0, 60.0, 400.0, 300.0);
    wm.dispatch(WmAction::ResizeFloating {
        window: w2,
        x: base.x,
        y: base.y,
        width: base.width,
        height: base.height,
    });
    let mut drag = DragController::new();
    let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let north_grab = Vec2::new(base.x + 200.0, base.y + 2.0);
    let ev_p = drag.on_mouse_press(
        out_id,
        north_grab,
        VP,
        &cam,
        &wm,
        &[],
        &empty_tbs,
        TB_H,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(ev_p.consumed);

    // Releasing a DIFFERENT button (Right) while Left-dragging must NOT be consumed!
    let ev_other = drag.on_mouse_release(out_id, north_grab, VP, &cam, &wm, MouseButton::Right);
    assert!(
        !ev_other.consumed,
        "non-drag button release must pass through"
    );
    assert!(drag.is_active(), "Left drag must stay active");

    // Dragging North edge 100px above the 28px top bar must clamp y to 28.0 and keep South edge pinned!
    let ev_m = drag.on_mouse_move(out_id, north_grab + Vec2::new(0.0, -100.0), VP, &cam, &wm);
    apply(&mut wm, &ev_m);
    let r = wm.floating_rect(w2).unwrap();
    close(r.y, 28.0);
    close(r.bottom(), base.bottom());

    let ev_rel = drag.on_mouse_release(
        out_id,
        north_grab + Vec2::new(0.0, -100.0),
        VP,
        &cam,
        &wm,
        MouseButton::Left,
    );
    assert!(ev_rel.consumed);
    assert!(!drag.is_active());
}

#[test]
fn xdg_edges_decode_and_client_move_resize_requests_drive_drag() {
    assert_eq!(ResizeEdge::from_xdg_edges(0), None);
    assert_eq!(ResizeEdge::from_xdg_edges(1), Some(ResizeEdge::N));
    assert_eq!(ResizeEdge::from_xdg_edges(2), Some(ResizeEdge::S));
    assert_eq!(ResizeEdge::from_xdg_edges(4), Some(ResizeEdge::W));
    assert_eq!(ResizeEdge::from_xdg_edges(8), Some(ResizeEdge::E));
    assert_eq!(ResizeEdge::from_xdg_edges(5), Some(ResizeEdge::NW));
    assert_eq!(ResizeEdge::from_xdg_edges(9), Some(ResizeEdge::NE));
    assert_eq!(ResizeEdge::from_xdg_edges(6), Some(ResizeEdge::SW));
    assert_eq!(ResizeEdge::from_xdg_edges(10), Some(ResizeEdge::SE));
    assert_eq!(ResizeEdge::from_xdg_edges(3), None); // N+S invalid
    assert_eq!(ResizeEdge::from_xdg_edges(12), None); // W+E invalid

    let (mut wm, out_id, _, cam, w1, w2) = setup_wm();
    let mut drag = DragController::new();

    // Client move on tiled window starts TileReorder immediately.
    let ev_tile = drag.begin_client_move(out_id, w1, Vec2::new(120.0, 80.0), VP, &cam, &wm);
    assert!(ev_tile.consumed);
    assert_eq!(ev_tile.cursor, DragCursorHint::Grabbing);
    assert_eq!(drag.active_window(), Some(w1));
    drag.cancel();

    // Client resize on tiled window is ignored (tiled uses strip width presets).
    let ev_tiled_rsz = drag.begin_client_resize(out_id, w1, 10, Vec2::new(120.0, 80.0), &wm);
    assert!(!ev_tiled_rsz.consumed);
    assert!(!drag.is_active());

    // Client move + resize on floating window work end-to-end.
    wm.dispatch(WmAction::FocusWindow(w2));
    wm.dispatch(WmAction::ToggleFloating);
    let start = wm.floating_rect(w2).expect("floating rect");
    let ev_rsz = drag.begin_client_resize(out_id, w2, 10, Vec2::new(500.0, 400.0), &wm);
    assert!(ev_rsz.consumed);
    assert_eq!(ev_rsz.cursor, DragCursorHint::ResizeNWSE);
    let ev_m = drag.on_mouse_move(out_id, Vec2::new(540.0, 430.0), VP, &cam, &wm);
    apply(&mut wm, &ev_m);
    let resized = wm.floating_rect(w2).expect("resized rect");
    close(resized.width, start.width + 40.0);
    close(resized.height, start.height + 30.0);
}

#[test]
fn camera_pan_tiled_and_floating_drag_work_at_far_panned_column() {
    let (mut wm, out_id, ws_id, mut cam, w1, w2) = setup_wm();
    assert_eq!(wm.navigation_mode, NavigationMode::CameraPan);
    // Expand w1 and w2 to full width so subsequent columns genuinely overflow past x > 2000
    // under Option A's 100%-viewport-fill tiling model.
    wm.dispatch(WmAction::FocusWindow(w1));
    wm.dispatch(WmAction::ToggleFullWidth);
    wm.dispatch(WmAction::FocusWindow(w2));
    wm.dispatch(WmAction::ToggleFullWidth);
    let w3 = wm
        .open_window(WindowSpec::new(SurfaceId(12), "w3", "term"))
        .unwrap();
    let w4 = wm
        .open_window(WindowSpec::new(SurfaceId(13), "w4", "term"))
        .unwrap();
    let w5 = wm
        .open_window(WindowSpec::new(SurfaceId(14), "w5", "term"))
        .unwrap();
    wm.snap_views();

    let wa = wm.working_area(out_id);
    let (target, zoom) =
        crate::camera_framing::compute_ortho_camera(&wm, out_id, VP, wa, false, 0.55);
    cam.target = target;
    cam.zoom = zoom;
    assert!(wm.windows[&w5].pose.translation.x > 2000.0);

    // Start a tiled drag on w5's titlebar at far panned world X and verify strip_pt + hint match!
    let vp_mat = cam.view_proj(VP);
    let w5_tl = wm.windows[&w5].pose.translation;
    let ndc = vp_mat.project_point3(w5_tl + glam::Vec3::new(100.0, -10.0, 0.0));
    let press_px = Vec2::new((ndc.x + 1.0) * 0.5 * VP.0, (1.0 - ndc.y) * 0.5 * VP.1);
    let mut drag = DragController::new();
    let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let ev_p = drag.on_mouse_press(
        out_id,
        press_px,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(
        ev_p.consumed,
        "press on far panned titlebar must start drag"
    );
    let w4_tl = wm.windows[&w4].pose.translation;
    let ndc_dst = vp_mat.project_point3(w4_tl + glam::Vec3::new(100.0, -200.0, 0.0));
    let dst_px = Vec2::new(
        (ndc_dst.x + 1.0) * 0.5 * VP.0,
        (1.0 - ndc_dst.y) * 0.5 * VP.1,
    );
    let ev_m = drag.on_mouse_move(out_id, dst_px, VP, &cam, &wm);
    assert!(ev_m.consumed);
    let hint = drag
        .drag_hint_for_output(out_id, &wm)
        .expect("hint at far column");
    assert!(
        hint.x > 1400.0,
        "CameraPan drag hint must sit at true world X (> 1400), got {:?}",
        hint
    );
    let ev_r = drag.on_mouse_release(out_id, dst_px, VP, &cam, &wm, MouseButton::Left);
    apply(&mut wm, &ev_r);
    assert!(wm.workspaces[&ws_id].layout.windows().contains(&w3));

    // Floating window at far panned offset also drags 1:1 with cursor!
    wm.dispatch(WmAction::FocusWindow(w5));
    wm.dispatch(WmAction::ToggleFloating);
    wm.snap_views();
    let f_start = wm.floating_rect(w5).expect("floating rect");
    let f_tl = wm.windows[&w5].pose.translation;
    let f_ndc = cam
        .view_proj(VP)
        .project_point3(f_tl + glam::Vec3::new(60.0, -10.0, 0.0));
    let f_press = Vec2::new((f_ndc.x + 1.0) * 0.5 * VP.0, (1.0 - f_ndc.y) * 0.5 * VP.1);
    let ev_fp = drag.on_mouse_press(
        out_id,
        f_press,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(ev_fp.consumed, "floating titlebar press at far camera X");
    let ev_fm = drag.on_mouse_move(out_id, f_press + Vec2::new(45.0, 25.0), VP, &cam, &wm);
    apply(&mut wm, &ev_fm);
    let f_moved = wm.floating_rect(w5).expect("moved floating rect");
    close(f_moved.x, f_start.x + 45.0);
    close(f_moved.y, f_start.y + 25.0);
}

#[test]
fn split_gutter_hover_drag_and_double_click_equalize_work_for_columns_and_stacks() {
    let (mut wm, out_id, ws_id, cam, w1, w2) = setup_wm();
    // Split w2 horizontally so we have both a vertical column seam (between w1 and [w2/w3])
    // and a horizontal stack seam (between w2 and w3).
    wm.dispatch(WmAction::FocusWindow(w2));
    let w3 = wm
        .open_window_split(
            WindowSpec::new(SurfaceId(12), "w3", "term"),
            glyph_wm::SplitPlacement::Horizontal,
        )
        .unwrap();
    wm.snap_views();

    let gutters = wm.split_gutters(out_id);
    let v_gutter = gutters
        .iter()
        .find(|g| g.orientation == GutterOrientation::Vertical)
        .copied()
        .expect("vertical column seam");
    let h_gutter = gutters
        .iter()
        .find(|g| g.orientation == GutterOrientation::Horizontal)
        .copied()
        .expect("horizontal stack seam");

    let v_mid = Vec2::new(
        v_gutter.rect.x + v_gutter.rect.width * 0.5,
        v_gutter.rect.y + v_gutter.rect.height * 0.5,
    );
    let h_mid = Vec2::new(
        h_gutter.rect.x + h_gutter.rect.width * 0.5,
        h_gutter.rect.y + h_gutter.rect.height * 0.5,
    );

    let mut drag = DragController::new();
    let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

    // 1. Hover cursor hints match ColResize / RowResize.
    assert_eq!(
        drag.hover_cursor(out_id, v_mid, VP, &cam, &wm, &[], &tbs, 26.0),
        DragCursorHint::ColResize
    );
    assert_eq!(
        drag.hover_cursor(out_id, h_mid, VP, &cam, &wm, &[], &tbs, 26.0),
        DragCursorHint::RowResize
    );

    // 2. Drag vertical seam +180px right: w1 grows by +180, w2/w3 shrink by -180.
    let w1_before = wm.windows[&w1].bounds.width;
    let w2_before = wm.windows[&w2].bounds.width;
    let t0 = Instant::now();
    let ev_p = drag.on_mouse_press_at(
        out_id,
        v_mid,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
        t0,
    );
    assert!(ev_p.consumed);
    assert_eq!(ev_p.cursor, DragCursorHint::ColResize);
    assert_eq!(
        ev_p.actions,
        vec![WmAction::BeginResizeColumnSeam {
            left_col: v_gutter.col
        }]
    );
    apply(&mut wm, &ev_p);
    assert!(wm.windows[&w1].flags.resizing);
    assert!(wm.windows[&w2].flags.resizing);
    assert!(wm.windows[&w3].flags.resizing);
    assert_eq!(drag.direct_snap_workspace(), Some(ws_id));

    let ev_m = drag.on_mouse_move(out_id, v_mid + Vec2::new(180.0, 0.0), VP, &cam, &wm);
    assert!(ev_m.consumed);
    assert_eq!(ev_m.cursor, DragCursorHint::ColResize);
    apply(&mut wm, &ev_m);
    close(wm.windows[&w1].bounds.width, w1_before + 180.0);
    close(wm.windows[&w2].bounds.width, w2_before - 180.0);
    close(wm.windows[&w3].bounds.width, w2_before - 180.0);

    let ev_r = drag.on_mouse_release(
        out_id,
        v_mid + Vec2::new(180.0, 0.0),
        VP,
        &cam,
        &wm,
        MouseButton::Left,
    );
    assert!(ev_r.consumed);
    assert_eq!(ev_r.actions, vec![WmAction::EndResizeDrag]);
    apply(&mut wm, &ev_r);
    assert!(!wm.windows[&w1].flags.resizing);
    assert!(!wm.windows[&w2].flags.resizing);
    assert!(!wm.windows[&w3].flags.resizing);
    assert!(!drag.is_active());
    assert_eq!(drag.direct_snap_workspace(), None);

    // 3. Drag horizontal stack seam +110px down: w2 grows by +110, w3 shrinks by -110.
    let h_gutter2 = wm
        .split_gutters(out_id)
        .into_iter()
        .find(|g| g.orientation == GutterOrientation::Horizontal)
        .expect("horizontal seam after col drag");
    let h_mid2 = Vec2::new(
        h_gutter2.rect.x + h_gutter2.rect.width * 0.5,
        h_gutter2.rect.y + h_gutter2.rect.height * 0.5,
    );
    let h2_before = wm.windows[&w2].bounds.height;
    let h3_before = wm.windows[&w3].bounds.height;
    let t1 = t0 + Duration::from_secs(1);
    let ev_hp = drag.on_mouse_press_at(
        out_id,
        h_mid2,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
        t1,
    );
    assert!(ev_hp.consumed && ev_hp.cursor == DragCursorHint::RowResize);
    assert_eq!(
        ev_hp.actions,
        vec![WmAction::BeginResizeStackSeam {
            col: h_gutter2.col,
            top_idx: h_gutter2.row.unwrap(),
        }]
    );
    apply(&mut wm, &ev_hp);
    assert!(!wm.windows[&w1].flags.resizing);
    assert!(wm.windows[&w2].flags.resizing);
    assert!(wm.windows[&w3].flags.resizing);
    let ev_hm = drag.on_mouse_move(out_id, h_mid2 + Vec2::new(0.0, 110.0), VP, &cam, &wm);
    apply(&mut wm, &ev_hm);
    close(wm.windows[&w2].bounds.height, h2_before + 110.0);
    close(wm.windows[&w3].bounds.height, h3_before - 110.0);
    let ev_hr = drag.on_mouse_release(
        out_id,
        h_mid2 + Vec2::new(0.0, 110.0),
        VP,
        &cam,
        &wm,
        MouseButton::Left,
    );
    assert_eq!(ev_hr.actions, vec![WmAction::EndResizeDrag]);
    apply(&mut wm, &ev_hr);
    assert!(!wm.windows[&w2].flags.resizing);
    assert!(!wm.windows[&w3].flags.resizing);

    // 4. Double-click on the moved vertical gutter dispatches EqualizeSplits and restores 50/50!
    let v_gutter2 = wm
        .split_gutters(out_id)
        .into_iter()
        .find(|g| g.orientation == GutterOrientation::Vertical)
        .expect("moved vertical seam");
    let v_mid2 = Vec2::new(
        v_gutter2.rect.x + v_gutter2.rect.width * 0.5,
        v_gutter2.rect.y + v_gutter2.rect.height * 0.5,
    );
    let t2 = t1 + Duration::from_secs(1);
    let ev_c1 = drag.on_mouse_press_at(
        out_id,
        v_mid2,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
        t2,
    );
    assert!(ev_c1.consumed);
    assert_eq!(
        ev_c1.actions,
        vec![WmAction::BeginResizeColumnSeam {
            left_col: v_gutter2.col
        }]
    );
    apply(&mut wm, &ev_c1);
    let ev_c1_rel = drag.on_mouse_release(out_id, v_mid2, VP, &cam, &wm, MouseButton::Left);
    assert_eq!(ev_c1_rel.actions, vec![WmAction::EndResizeDrag]);
    apply(&mut wm, &ev_c1_rel);

    let ev_c2 = drag.on_mouse_press_at(
        out_id,
        v_mid2,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
        t2 + Duration::from_millis(120),
    );
    assert!(ev_c2.consumed);
    assert_eq!(ev_c2.actions, vec![WmAction::EqualizeSplits]);
    assert!(!drag.is_active());
    apply(&mut wm, &ev_c2);
    close(wm.windows[&w1].bounds.width, w1_before);
    close(wm.windows[&w2].bounds.width, w2_before);
    close(wm.windows[&w2].bounds.height, h2_before);
    close(wm.windows[&w3].bounds.height, h3_before);

    // 5. Floating window covering the gutter occludes gutter hover and press.
    let wf = wm
        .open_window(WindowSpec::new(SurfaceId(13), "float", "term"))
        .unwrap();
    wm.dispatch(WmAction::FocusWindow(wf));
    wm.dispatch(WmAction::ToggleFloating);
    wm.dispatch(WmAction::ResizeFloating {
        window: wf,
        x: v_mid.x - 120.0,
        y: v_mid.y - 80.0,
        width: 240.0,
        height: 160.0,
    });
    assert_eq!(
        drag.hover_cursor(out_id, v_mid, VP, &cam, &wm, &[], &tbs, 26.0),
        DragCursorHint::Default
    );
}

#[test]
fn overview_and_perspective_drag_target_adjacent_grid_column_by_2d_distance() {
    let (mut wm, out_id, ws0, mut cam, w1, w2) = setup_wm();
    let grid_row0 = wm.workspace_grid(out_id)[0].clone();
    assert_eq!(grid_row0.len(), 2, "row 0 has (0,0) + trailing empty (0,1)");
    let ws_right = grid_row0[1];
    assert_ne!(ws0, ws_right);

    // Toggle Overview so both (0,0) and trailing empty (0,1) are reachable in 2D.
    wm.dispatch(WmAction::ToggleOverview);
    wm.snap_views();
    let wa = wm.working_area(out_id);
    let (ov_target, ov_zoom) =
        crate::camera_framing::compute_ortho_camera(&wm, out_id, VP, wa, true, 0.35);
    cam.projection = CameraProjection::Ortho;
    cam.target = ov_target;
    cam.zoom = ov_zoom;

    let project = |c: &StageCamera, world: glam::Vec3| -> Vec2 {
        let ndc = c.view_proj(VP).project_point3(world);
        Vec2::new((ndc.x + 1.0) * 0.5 * VP.0, (1.0 - ndc.y) * 0.5 * VP.1)
    };

    // Press on w2's titlebar, drag horizontally right into empty viewport (0, 1).
    let w2_tl = wm.windows[&w2].pose.translation;
    let press_px = project(&cam, w2_tl + glam::Vec3::new(80.0, -10.0, 0.0));
    let ws_right_origin = wm.workspaces[&ws_right].world_origin;
    let drop_world = ws_right_origin + glam::Vec3::new(wa.width * 0.5, -wa.height * 0.5, 0.0);
    let drop_px = project(&cam, drop_world);

    let mut drag = DragController::new();
    let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let ev_p = drag.on_mouse_press(
        out_id,
        press_px,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(ev_p.consumed);
    let ev_m = drag.on_mouse_move(out_id, drop_px, VP, &cam, &wm);
    assert!(ev_m.consumed);

    // Drag hint must sit cleanly inside (0, 1) (not bleeding left into (0, 0)).
    let hint = drag
        .drag_hint_for_output(out_id, &wm)
        .expect("drag hint on empty (0,1)");
    assert!(
        hint.x >= ws_right_origin.x,
        "drag hint must sit inside (0,1): hint={hint:?} ws_right={ws_right_origin:?}"
    );
    let ev_r = drag.on_mouse_release(out_id, drop_px, VP, &cam, &wm, MouseButton::Left);
    apply(&mut wm, &ev_r);
    assert_eq!(
        wm.window_workspace.get(&w2),
        Some(&ws_right),
        "dropping in Overview onto (0, 1) must move w2 into (0, 1), not snap back to (0, 0)"
    );
    assert_eq!(wm.window_workspace.get(&w1), Some(&ws0));

    // Now verify 3D Perspective drag back from (0, 1) -> (0, 0) and across to new (0, 2).
    wm.dispatch(WmAction::ToggleOverview);
    wm.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    wm.snap_views();
    let p3_cam = crate::camera_framing::compute_perspective_landing(
        &wm,
        out_id,
        VP,
        wa,
        &crate::live_config::ComposeConfig::default(),
        StageCamera::default().fov_y,
    );
    let grid_after = wm.workspace_grid(out_id)[0].clone();
    let ws_col2 = grid_after[2];
    let ws_col2_origin = wm.workspaces[&ws_col2].world_origin;
    let col2_center_px = project(
        &p3_cam,
        ws_col2_origin + glam::Vec3::new(wa.width * 0.5, -wa.height * 0.5, 0.0),
    );
    let (picked_ws, _) = screen_to_workspace_strip(&wm, out_id, col2_center_px, VP, &p3_cam)
        .expect("3D pick on (0, 2)");
    assert_eq!(
        picked_ws, ws_col2,
        "3D Perspective 2D scoring must resolve (0, 2) cleanly"
    );

    // Even after opening a 260px sidebar while pinned in 3D Perspective (working_area !=
    // layout_area), split-gutter hit-testing via `screen_to_output_local` and workspace
    // picking via `screen_to_workspace_strip` stay aligned with the pinned `layout_area`.
    wm.dispatch(WmAction::FocusWindow(w1));
    wm.open_window(WindowSpec::new(SurfaceId(103), "c", "term"))
        .unwrap();
    wm.add_layer_surface(
        out_id,
        SurfaceId(9099),
        glyph_wm::LayerZ::Top,
        glyph_wm::LayerAnchor::LEFT_RAIL,
        (260.0, 0.0),
        [0.0; 4],
        260.0,
        glyph_wm::KeyboardInteractivity::None,
    );
    wm.snap_views();
    let wa_open = wm.working_area(out_id);
    let la_pinned = wm.layout_area(out_id);
    assert_ne!(wa_open, la_pinned);
    let p3_shifted = crate::camera_framing::compute_perspective_landing(
        &wm,
        out_id,
        VP,
        wa_open,
        &crate::live_config::ComposeConfig::default(),
        StageCamera::default().fov_y,
    );
    let gutter = wm
        .split_gutters(out_id)
        .into_iter()
        .next()
        .expect("column gutter between two panes on ws0");
    let ws0_origin = wm.workspaces[&ws0].world_origin;
    let gutter_world = ws0_origin
        + glam::Vec3::new(
            (gutter.rect.x + gutter.rect.width * 0.5) - la_pinned.x,
            -((gutter.rect.y + gutter.rect.height * 0.5) - la_pinned.y),
            0.0,
        );
    let gutter_px = project(&p3_shifted, gutter_world);
    assert!(
        hit_split_gutter(&wm, out_id, gutter_px, VP, &p3_shifted).is_some(),
        "split gutter in 3D with pinned layout_area != working_area must still hit cleanly"
    );
}

#[test]
fn titlebar_leading_inset_zone_suppresses_grab_cursor_and_drag_capture() {
    let (wm, out_id, _, cam, w1, _) = setup_wm();
    let theme = ThemeTokens::default();
    let w1_bounds = wm.windows[&w1].bounds;
    let w1_pose = wm.windows[&w1].pose;
    let leading_inset = 72.0;
    let tb = build_title_bar(
        &TitleBarModel {
            window_id: w1.0,
            title: "w1".to_owned(),
            app_id: "glyph.terminal".to_owned(),
            focused: true,
            urgent: false,
            tabs: vec![],
            status_badge: None,
            leading_inset,
            ..TitleBarModel::default()
        },
        w1_bounds.width,
        &theme,
    );
    let mut tbs = HashMap::new();
    tbs.insert(w1, tb);

    let mut drag = DragController::new();
    // Point inside [0, leading_inset) over the native macOS traffic lights:
    // hover must stay Default (no Grab cursor) and press must NOT consume/start drag.
    let over_lights = Vec2::new(w1_pose.translation.x + 24.0, -w1_pose.translation.y + 12.0);
    assert_eq!(
        drag.hover_cursor(
            out_id,
            over_lights,
            VP,
            &cam,
            &wm,
            &[],
            &tbs,
            theme.titlebar_height,
        ),
        DragCursorHint::Default
    );
    let press_lights = drag.on_mouse_press(
        out_id,
        over_lights,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        theme.titlebar_height,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(!press_lights.consumed);
    assert!(!drag.is_active());

    // Point past `leading_inset` in the draggable titlebar body:
    // hover shows Grab and press starts a pending tile drag.
    let over_drag = Vec2::new(
        w1_pose.translation.x + leading_inset + 40.0,
        -w1_pose.translation.y + 12.0,
    );
    assert_eq!(
        drag.hover_cursor(
            out_id,
            over_drag,
            VP,
            &cam,
            &wm,
            &[],
            &tbs,
            theme.titlebar_height,
        ),
        DragCursorHint::Grab
    );
    let press_drag = drag.on_mouse_press(
        out_id,
        over_drag,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        theme.titlebar_height,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(press_drag.consumed);
    assert!(drag.is_active());
}

#[test]
fn floating_titlebar_thin_top_lip_avoids_resize_steal_and_pin_chip_passes_through() {
    let (mut wm, out_id, _, cam, _, w2) = setup_wm();
    wm.dispatch(WmAction::ToggleFloating);
    wm.dispatch(WmAction::ResizeFloating {
        window: w2,
        x: 300.0,
        y: 200.0,
        width: 440.0,
        height: 300.0,
    });
    let theme = ThemeTokens::default();
    let tb = build_title_bar(
        &TitleBarModel {
            window_id: w2.0,
            title: "Floating".into(),
            app_id: "term".into(),
            focused: true,
            floating: true,
            float_pinned: false,
            ..TitleBarModel::default()
        },
        440.0,
        &theme,
    );
    let pin_hb = tb
        .hit_boxes
        .iter()
        .find(|h| h.id == format!("titlebar:pin:{}", w2.0))
        .expect("floating pin hitbox");
    let pin_screen = Vec2::new(
        300.0 + pin_hb.rect[0] + pin_hb.rect[2] * 0.5,
        200.0 + pin_hb.rect[1] + pin_hb.rect[3] * 0.5,
    );
    let mut tbs = HashMap::new();
    tbs.insert(w2, tb);

    let mut drag = DragController::new();

    // 1. Top lip (y = 2.5 <= TOP_RESIZE_BORDER_PX) still offers North resize.
    let top_lip = Vec2::new(460.0, 202.5);
    assert_eq!(
        drag.hover_cursor(
            out_id,
            top_lip,
            VP,
            &cam,
            &wm,
            &[],
            &tbs,
            theme.titlebar_height,
        ),
        DragCursorHint::ResizeNS
    );

    // 2. Upper-middle titlebar (y = 6.0, previously stolen by 8px RESIZE_BORDER_PX!) now hovers
    //    `Grab` and cleanly starts `MoveFloating` (NOT ResizeFloating)!
    let upper_titlebar = Vec2::new(460.0, 206.0);
    assert_eq!(
        drag.hover_cursor(
            out_id,
            upper_titlebar,
            VP,
            &cam,
            &wm,
            &[],
            &tbs,
            theme.titlebar_height,
        ),
        DragCursorHint::Grab
    );
    let ev_move_press = drag.on_mouse_press(
        out_id,
        upper_titlebar,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        theme.titlebar_height,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(ev_move_press.consumed);
    assert_eq!(ev_move_press.cursor, DragCursorHint::Grabbing);
    assert_eq!(ev_move_press.actions, vec![WmAction::RaiseFloating(w2)]);
    assert!(!drag.is_resizing());
    drag.cancel();

    // 3. Pin toggle chip (`titlebar:pin:<id>`) shows Default hover cursor and is NOT consumed by
    //    DragController so PointerRouter handles the ToggleFloatPin click cleanly.
    assert_eq!(
        drag.hover_cursor(
            out_id,
            pin_screen,
            VP,
            &cam,
            &wm,
            &[],
            &tbs,
            theme.titlebar_height,
        ),
        DragCursorHint::Default
    );
    let ev_pin = drag.on_mouse_press(
        out_id,
        pin_screen,
        VP,
        &cam,
        &wm,
        &[],
        &tbs,
        theme.titlebar_height,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(!ev_pin.consumed);
    assert!(!drag.is_active());
}

#[test]
fn floating_drag_crosses_workspaces_in_overview_and_3d_perspective() {
    for use_3d in [false, true] {
        let (mut wm, out_id, w0, mut cam, _, w2) = setup_wm();
        let w1 = wm.create_workspace(out_id, "second").unwrap();
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::ToggleFloating);
        wm.dispatch(WmAction::ResizeFloating {
            window: w2,
            x: 300.0,
            y: 200.0,
            width: 400.0,
            height: 300.0,
        });

        let wa = wm.working_area(out_id);
        if use_3d {
            wm.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
            let (target, distance) = crate::camera_framing::compute_fit_all_perspective(
                &wm, out_id, VP, wa, 0.0, 0.0, cam.fov_y, 0.15,
            );
            cam.projection = CameraProjection::Perspective;
            cam.target = target;
            cam.distance = distance;
            cam.yaw = 0.0;
            cam.pitch = 0.0;
        } else {
            wm.dispatch(WmAction::ToggleFitAllOverview);
            let (target, zoom) =
                crate::camera_framing::compute_fit_all_ortho(&wm, out_id, VP, wa, 0.15);
            cam.target = target;
            cam.zoom = zoom;
        }
        // Frame camera so both w0 and w1 are comfortably inside the viewport.
        let w0_origin = wm.workspaces[&w0].world_origin;
        let w1_origin = wm.workspaces[&w1].world_origin;
        if !use_3d {
            cam.target = glam::Vec3::new(
                w0_origin.x + VP.0 * 0.5,
                0.5 * (w0_origin.y + w1_origin.y - VP.1),
                0.0,
            );
            cam.zoom = 0.35;
        } else {
            cam.target = glam::Vec3::new(
                w0_origin.x + VP.0 * 0.5,
                0.5 * (w0_origin.y + w1_origin.y - VP.1),
                0.0,
            );
            cam.distance = 3600.0;
        }

        let vp_mat = cam.view_proj(VP);
        let project = |world: glam::Vec3| -> Vec2 {
            let ndc = vp_mat.project_point3(world);
            Vec2::new((ndc.x + 1.0) * 0.5 * VP.0, (1.0 - ndc.y) * 0.5 * VP.1)
        };

        let f_tl = wm.windows[&w2].pose.translation;
        let press_px = project(f_tl + glam::Vec3::new(150.0, -12.0, 0.0));
        let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
        let mut drag = DragController::new();
        let ev_p = drag.on_mouse_press(
            out_id,
            press_px,
            VP,
            &cam,
            &wm,
            &[],
            &empty_tbs,
            TB_H,
            MouseButton::Left,
            Modifiers::default(),
            StageModKey::Super,
        );
        assert!(ev_p.consumed, "zoomed-out floating press (3d={use_3d})");
        apply(&mut wm, &ev_p);

        // Drag pointer onto workspace `w1` at desired window top-left (260, 180) + grab offset (150, 12).
        let target_world = glam::Vec3::new(
            w1_origin.x + 260.0 + 150.0,
            w1_origin.y - (180.0 + 12.0),
            w1_origin.z + wm.floating_z_lift,
        );
        let drag_px = project(target_world);
        let ev_m = drag.on_mouse_move(out_id, drag_px, VP, &cam, &wm);
        assert!(ev_m.consumed);
        assert!(
            matches!(
                ev_m.actions.as_slice(),
                [WmAction::MoveFloatingToWorkspace { window, workspace, .. }]
                    if *window == w2 && *workspace == w1
            ),
            "expected MoveFloatingToWorkspace onto w1 (3d={use_3d}), got {:?}",
            ev_m.actions
        );
        apply(&mut wm, &ev_m);
        assert_eq!(wm.window_workspace.get(&w2), Some(&w1));
        let moved = wm.floating_rect(w2).expect("moved rect on w1");
        assert!(
            (moved.x - 260.0).abs() < 4.0 && (moved.y - 180.0).abs() < 4.0,
            "floating window should land near (260, 180) on w1 (3d={use_3d}), got {moved:?}"
        );

        // Releasing after moving to `w1` emits RaiseFloating(w2) so `w1` becomes active cleanly.
        let ev_r = drag.on_mouse_release(out_id, drag_px, VP, &cam, &wm, MouseButton::Left);
        assert!(ev_r.consumed);
        assert_eq!(ev_r.actions, vec![WmAction::RaiseFloating(w2)]);
        apply(&mut wm, &ev_r);
        assert_eq!(wm.active_workspace(), Some(w1));
        assert_eq!(wm.focused_window(), Some(w2));
    }
}
