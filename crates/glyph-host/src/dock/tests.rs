use std::time::Instant;

use glam::Vec2;
use glyph_port::MouseButton;
use glyph_ui::{
    build_dock_collapsed_tab, build_dock_sidebar, DockListScrollBounds, DockSide, DockSidebarModel,
    DockSurfaceEntry, DockTab, DockViewportBounds, ThemeTokens, DOCK_COLLAPSED_TAB_SIZE,
};
use glyph_wm::{
    KeyboardInteractivity, LayerSurfaceId, LayerZ, OutputId, Rect2D, SurfaceId, WindowId,
    WindowSpec, WmAction, WmState, WorkspaceId,
};
use winit::window::CursorIcon;

use crate::input::{HostKeyCommand, VerticalWheel};

use super::*;

fn test_wm_with_dock_and_minimap() -> (WmState, OutputId, LayerSurfaceId, LayerSurfaceId) {
    let mut wm = WmState::new();
    let (out, _ws) = wm.add_output("DP-1", (1440.0, 900.0), 1.0);
    let cfg = DockConfig::default();
    let (anchor, size, excl) = dock_layer_layout(&cfg, 1440.0);
    let dock_id = wm
        .add_layer_surface(
            out,
            SurfaceId(1001),
            LayerZ::Top,
            anchor,
            size,
            [0.0; 4],
            excl,
            KeyboardInteractivity::None,
        )
        .expect("dock layer");
    let minimap_id = wm
        .add_layer_surface(
            out,
            SurfaceId(1002),
            LayerZ::Overlay,
            glyph_wm::LayerAnchor {
                top: false,
                bottom: true,
                left: false,
                right: true,
            },
            (240.0, 128.0),
            [0.0, 12.0, 12.0, 0.0],
            0.0,
            KeyboardInteractivity::None,
        )
        .expect("minimap layer");
    (wm, out, dock_id, minimap_id)
}

#[test]
fn dock_config_validation_and_patch_round_trip() {
    let base = DockConfig::default();
    assert!(base.validate().is_ok());

    let mut bad_low = base.clone();
    bad_low.width = DOCK_MIN_WIDTH - 1.0;
    assert!(bad_low.validate().is_err());

    let mut bad_high = base.clone();
    bad_high.width = DOCK_MAX_WIDTH + 1.0;
    assert!(bad_high.validate().is_err());

    let mut bad_nan = base.clone();
    bad_nan.width = f32::NAN;
    assert!(bad_nan.validate().is_err());
}

#[test]
fn hover_is_kept_only_for_the_row_styles_that_draw_it() {
    use glyph_ui::DockRowStyle;

    // Default (`Cards`) draws hover: pointer hit id is tracked and deduplicated.
    let mut dock = DockController::new(DockConfig::default());
    assert_eq!(dock.config().row_style, DockRowStyle::Cards);
    assert!(dock.set_hovered(Some("dock:attach:agents/4")));
    assert_eq!(dock.hovered(), Some("dock:attach:agents/4"));

    // Classic rows draw no hover: switching to Classic forgets the pointer, and nothing is kept.
    dock.set_row_style(DockRowStyle::Classic);
    assert_eq!(dock.hovered(), None);
    assert!(!dock.set_hovered(Some("dock:attach:agents/4")));
    assert_eq!(dock.hovered(), None);

    dock.set_row_style(DockRowStyle::TwoLine);
    assert!(dock.set_hovered(Some("dock:attach:agents/4")));
    assert_eq!(dock.hovered(), Some("dock:attach:agents/4"));
    // The same box again is no change; another one, or none, is.
    assert!(!dock.set_hovered(Some("dock:attach:agents/4")));
    assert!(dock.set_hovered(Some("dock:close:21")));
    assert!(dock.set_hovered(None));
    assert!(!dock.set_hovered(None));
    // Updating DockConfig to Classic also clears hover.
    assert!(dock.set_hovered(Some("dock:close:21")));
    dock.set_config(DockConfig {
        row_style: DockRowStyle::Classic,
        ..DockConfig::default()
    });
    assert_eq!(dock.hovered(), None);

    // The pointer's box is the topmost one under it, in the dock's own coordinates.
    let model = glyph_ui::DockSidebarModel::default();
    let dl = glyph_ui::build_dock_sidebar(&model, (240.0, 600.0), &glyph_ui::ThemeTokens::dark());
    let rect = Rect2D::new(100.0, 0.0, 240.0, 600.0);
    let collapse = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:toggle_collapse")
        .expect("the collapse button")
        .rect;
    let on_it = Vec2::new(100.0 + collapse[0] + 2.0, collapse[1] + 2.0);
    assert_eq!(
        dock_hit_at(Some(rect), Some(&dl), on_it),
        Some("dock:toggle_collapse")
    );
    assert_eq!(
        dock_hit_at(Some(rect), Some(&dl), Vec2::new(50.0, 10.0)),
        None
    );
    assert_eq!(dock_hit_at(None, Some(&dl), on_it), None);
}

#[test]
fn layer_sync_updates_working_area_shifts_minimap_and_toggles_visibility() {
    let (mut wm, out, dock_id, minimap_id) = test_wm_with_dock_and_minimap();

    // Default Left 240px: working area starts at x=240, width=1200; minimap at right edge.
    let (wa, placed) = wm.layers_for_output(out);
    assert_eq!(wa, Rect2D::new(240.0, 0.0, 1200.0, 900.0));
    let map_left = placed.iter().find(|p| p.id == minimap_id).unwrap();
    assert!((map_left.rect.x - (1440.0 - 12.0 - 240.0)).abs() < 1e-3);

    // Dock Right 300px: working area x=0, width=1140; minimap shifts left of right dock!
    let mut cfg = DockConfig {
        side: DockSide::Right,
        width: 300.0,
        collapsed: false,
        minimap_visible: true,
        ..DockConfig::default()
    };
    assert!(sync_output_dock_and_minimap_layers(
        &mut wm, dock_id, minimap_id, &cfg
    ));
    let (wa, placed) = wm.layers_for_output(out);
    assert_eq!(wa, Rect2D::new(0.0, 0.0, 1140.0, 900.0));
    let map_right = placed.iter().find(|p| p.id == minimap_id).unwrap();
    assert!(
        (map_right.rect.x - (1440.0 - 300.0 - 12.0 - 240.0)).abs() < 1e-3,
        "minimap must clear right dock: {:?}",
        map_right.rect
    );

    // Hide minimap: minimap disappears from placed layers completely.
    cfg.minimap_visible = false;
    assert!(sync_output_dock_and_minimap_layers(
        &mut wm, dock_id, minimap_id, &cfg
    ));
    let (_, placed) = wm.layers_for_output(out);
    assert!(placed.iter().all(|p| p.id != minimap_id));

    // Collapse dock: full 1440x900 working area reclaimed, pull-tab vertically centered on right.
    cfg.collapsed = true;
    assert!(sync_output_dock_and_minimap_layers(
        &mut wm, dock_id, minimap_id, &cfg
    ));
    let (wa, placed) = wm.layers_for_output(out);
    assert_eq!(wa, Rect2D::new(0.0, 0.0, 1440.0, 900.0));
    let tab = placed.iter().find(|p| p.id == dock_id).unwrap();
    assert!((tab.rect.width - DOCK_COLLAPSED_TAB_SIZE.0).abs() < 1e-3);
    assert!((tab.rect.height - DOCK_COLLAPSED_TAB_SIZE.1).abs() < 1e-3);
    assert!((tab.rect.x - (1440.0 - DOCK_COLLAPSED_TAB_SIZE.0)).abs() < 1e-3);
}

#[test]
fn resize_drag_clamps_width_both_sides_and_escape_reverts() {
    let mut ctrl = DockController::new(DockConfig::default());
    let out = OutputId(1);
    let viewport = (1440.0, 900.0);
    let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);

    // Hover on right inner edge of left dock shows EwResize.
    assert_eq!(
        ctrl.hover_cursor(Some(dock_rect), None, Vec2::new(238.0, 400.0)),
        Some(CursorIcon::EwResize)
    );

    // Press on inner edge starts resize drag.
    let ev = ctrl.on_mouse_press(
        out,
        Vec2::new(238.0, 400.0),
        viewport,
        Some(dock_rect),
        None,
        MouseButton::Left,
    );
    assert!(ev.consumed);
    assert!(ctrl.is_resizing());

    // Drag right by +100px -> width 340 (live preview only: not committed until release).
    let mv = ctrl.on_mouse_move(out, Vec2::new(338.0, 400.0), viewport);
    assert!(mv.consumed && mv.config_mutated && !mv.config_committed);
    assert_eq!(ctrl.config().width, 340.0);

    // Drag way past max -> clamps to DOCK_MAX_WIDTH (480).
    let _ = ctrl.on_mouse_move(out, Vec2::new(900.0, 400.0), viewport);
    assert_eq!(ctrl.config().width, DOCK_MAX_WIDTH);

    // Escape cancels and reverts to pre-drag width (240).
    assert!(ctrl.cancel_drag_revert());
    assert!(!ctrl.is_pointer_active());
    assert_eq!(ctrl.config().width, 240.0);

    // Right-docked resize: dragging LEFT widens the sidebar.
    ctrl.config.side = ctrl.config.side.flipped();
    let right_rect = Rect2D::new(1440.0 - 240.0, 0.0, 240.0, 900.0);
    let ev = ctrl.on_mouse_press(
        out,
        Vec2::new(1440.0 - 238.0, 300.0),
        viewport,
        Some(right_rect),
        None,
        MouseButton::Left,
    );
    assert!(ev.consumed && ctrl.is_resizing());
    let mv = ctrl.on_mouse_move(out, Vec2::new(1440.0 - 318.0, 300.0), viewport);
    assert!(mv.config_mutated && !mv.config_committed);
    assert_eq!(ctrl.config().width, 320.0);
    let rel = ctrl.on_mouse_release(MouseButton::Left);
    assert!(rel.consumed && rel.config_committed && !ctrl.is_pointer_active());
    assert_eq!(ctrl.config().width, 320.0);

    // Dragging away and back to the starting width commits nothing on release.
    let right_rect = Rect2D::new(1440.0 - 320.0, 0.0, 320.0, 900.0);
    let _ = ctrl.on_mouse_press(
        out,
        Vec2::new(1440.0 - 318.0, 300.0),
        viewport,
        Some(right_rect),
        None,
        MouseButton::Left,
    );
    let _ = ctrl.on_mouse_move(out, Vec2::new(1440.0 - 380.0, 300.0), viewport);
    let _ = ctrl.on_mouse_move(out, Vec2::new(1440.0 - 318.0, 300.0), viewport);
    let rel = ctrl.on_mouse_release(MouseButton::Left);
    assert!(rel.consumed && !rel.config_committed);
    assert_eq!(ctrl.config().width, 320.0);
}

#[test]
fn header_drag_moves_dock_left_and_right_across_midpoint() {
    let theme = ThemeTokens::dark();
    let mut ctrl = DockController::new(DockConfig::default());
    let out = OutputId(1);
    let viewport = (1440.0, 900.0);
    let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
    let dl = build_dock_sidebar(&DockSidebarModel::default(), (240.0, 900.0), &theme);
    let grip = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:drag_move")
        .unwrap();
    let start = Vec2::new(grip.rect[0] + 20.0, grip.rect[1] + grip.rect[3] * 0.5);

    assert_eq!(
        ctrl.hover_cursor(Some(dock_rect), Some(&dl), start),
        Some(CursorIcon::Grab)
    );
    let ev = ctrl.on_mouse_press(
        out,
        start,
        viewport,
        Some(dock_rect),
        Some(&dl),
        MouseButton::Left,
    );
    assert!(ev.consumed);

    // Moving past viewport midpoint snaps to Right (mid-drag preview, not yet committed).
    let mv = ctrl.on_mouse_move(out, Vec2::new(900.0, start.y), viewport);
    assert!(mv.consumed && mv.config_mutated && !mv.config_committed);
    assert_eq!(ctrl.config().side, DockSide::Right);
    assert_eq!(mv.actions, vec![DockAction::SetSide(DockSide::Right)]);
    assert!(ctrl.is_moving());

    // Moving back left of midpoint snaps back to Left -> releasing does not commit.
    let mv2 = ctrl.on_mouse_move(out, Vec2::new(300.0, start.y), viewport);
    assert!(mv2.config_mutated && !mv2.config_committed);
    assert_eq!(ctrl.config().side, DockSide::Left);

    let rel = ctrl.on_mouse_release(MouseButton::Left);
    assert!(rel.consumed && !rel.config_committed);
    assert!(!ctrl.is_pointer_active());

    // Releasing on Right commits the side change.
    let _ = ctrl.on_mouse_press(
        out,
        start,
        viewport,
        Some(dock_rect),
        Some(&dl),
        MouseButton::Left,
    );
    let _ = ctrl.on_mouse_move(out, Vec2::new(900.0, start.y), viewport);
    let rel = ctrl.on_mouse_release(MouseButton::Left);
    assert!(rel.consumed && rel.config_committed);
    assert_eq!(ctrl.config().side, DockSide::Right);
}

#[test]
fn dock_button_clicks_and_collapsed_tab_expand_dispatch_cleanly() {
    let theme = ThemeTokens::dark();
    let mut ctrl = DockController::new(DockConfig::default());
    let out = OutputId(1);
    let viewport = (1440.0, 900.0);
    let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
    let model = DockSidebarModel {
        workspaces: vec![(1, "main".into(), true, false)],
        minimap_visible: true,
        fleet_enabled: true,
        show_hidden_terminals: false,
        hidden_terminal_count: 2,
        group_sort_label: "Host".into(),
        surfaces: vec![DockSurfaceEntry {
            window_id: 42,
            workspace_id: 1,
            workspace_name: "main".into(),
            on_active_workspace: true,
            title: "shell".into(),
            kind_badge: "TERM".into(),
            focused: true,
            ..DockSurfaceEntry::default()
        }],
        hidden_terminals: vec![glyph_ui::DockHiddenTerminalEntry {
            termd_id: "workstation".into(),
            title: "workstation".into(),
            subtitle: "local".into(),
            open: true,
            machine: Some(false),
            is_local: true,
            ..glyph_ui::DockHiddenTerminalEntry::default()
        }],
        ..DockSidebarModel::default()
    };
    let dl = build_dock_sidebar(&model, (240.0, 900.0), &theme);

    let click_id = |ctrl: &mut DockController, id: &str| {
        let hb = dl.hit_boxes.iter().find(|h| h.id == id).expect(id);
        let pt = Vec2::new(hb.rect[0] + hb.rect[2] * 0.5, hb.rect[1] + hb.rect[3] * 0.5);
        let res = ctrl.on_mouse_press(
            out,
            pt,
            viewport,
            Some(dock_rect),
            Some(&dl),
            MouseButton::Left,
        );
        let rel = ctrl.on_mouse_release(MouseButton::Left);
        assert!(!rel.config_committed);
        res
    };

    assert_eq!(
        parse_dock_hit_action("dock:toggle_minimap"),
        Some(DockAction::ToggleMinimap)
    );
    let r = click_id(&mut ctrl, "dock:toggle_hidden_terminals");
    assert!(r.config_mutated && r.config_committed);
    assert_eq!(r.actions, vec![DockAction::ToggleHiddenTerminals]);
    assert!(ctrl.config().show_hidden_terminals);

    let r = click_id(&mut ctrl, "dock:cycle_group_sort");
    assert!(r.config_mutated && r.config_committed);
    assert_eq!(r.actions, vec![DockAction::CycleGroupSort]);
    assert_eq!(ctrl.config().group_sort, DockGroupSort::Active);

    // 1-click row-style toggle cycles `Cards -> TwoLine -> Adaptive -> Compact -> Classic -> Cards`.
    assert_eq!(ctrl.config().row_style, glyph_ui::DockRowStyle::Cards);
    for expected in [
        glyph_ui::DockRowStyle::TwoLine,
        glyph_ui::DockRowStyle::Adaptive,
        glyph_ui::DockRowStyle::Compact,
        glyph_ui::DockRowStyle::Classic,
        glyph_ui::DockRowStyle::Cards,
    ] {
        let r = click_id(&mut ctrl, "dock:cycle_row_style");
        assert!(r.config_mutated && r.config_committed);
        assert_eq!(r.actions, vec![DockAction::CycleRowStyle]);
        assert_eq!(ctrl.config().row_style, expected);
    }

    let r = click_id(&mut ctrl, "dock:machine:workstation");
    assert!(!r.config_mutated && !r.config_committed);
    assert_eq!(
        r.actions,
        vec![DockAction::ToggleMachine("workstation".into())]
    );
    assert!(ctrl.is_machine_collapsed("WORKSTATION"));

    let r = click_id(&mut ctrl, "dock:spawn_host:workstation");
    assert_eq!(
        r.actions,
        vec![DockAction::SpawnOnHost("workstation".into())]
    );

    let r = click_id(&mut ctrl, "dock:toggle_settings");
    assert!(!r.config_mutated && !r.config_committed);
    assert_eq!(
        r.actions,
        vec![DockAction::Host(HostKeyCommand::ToggleSettings)]
    );

    let r = click_id(&mut ctrl, "dock:close:42");
    assert_eq!(r.actions, vec![DockAction::CloseSurface(WindowId(42))]);

    let r = click_id(&mut ctrl, "ws:1");
    assert_eq!(
        r.actions,
        vec![DockAction::Wm(WmAction::SwitchWorkspace(WorkspaceId(1)))]
    );

    let r = click_id(&mut ctrl, "dock:toggle_collapse");
    assert_eq!(r.actions, vec![DockAction::ToggleCollapse]);
    assert!(ctrl.config().collapsed);

    // Clicking collapsed pull-tab expands dock back.
    let tab_dl = build_dock_collapsed_tab(DockSide::Left, false, DOCK_COLLAPSED_TAB_SIZE, &theme);
    let tab_rect = Rect2D::new(
        0.0,
        422.0,
        DOCK_COLLAPSED_TAB_SIZE.0,
        DOCK_COLLAPSED_TAB_SIZE.1,
    );
    let exp = ctrl.on_mouse_press(
        out,
        Vec2::new(11.0, 450.0),
        viewport,
        Some(tab_rect),
        Some(&tab_dl),
        MouseButton::Left,
    );
    assert_eq!(exp.actions, vec![DockAction::ToggleCollapse]);
    assert!(!ctrl.config().collapsed);
    let _ = ctrl.on_mouse_release(MouseButton::Left);
}

#[test]
fn wheel_scroll_advances_and_clamps_without_dead_zone_or_leaking() {
    let mut ctrl = DockController::new(DockConfig::default());
    let rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
    let now = Instant::now();

    let b = |surfaces: (f32, f32), hidden: (f32, f32)| DockListScrollBounds {
        open_surfaces: DockViewportBounds {
            content_height: surfaces.0,
            viewport_height: surfaces.1,
        },
        hidden_terminals: DockViewportBounds {
            content_height: hidden.0,
            viewport_height: hidden.1,
        },
        live_apps: DockViewportBounds::default(),
    };

    // Outside dock -> not consumed.
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            Vec2::new(400.0, 400.0),
            Some(rect),
            None,
            VerticalWheel::Lines(1.0),
            now,
            b((400.0, 300.0), (0.0, 0.0)),
        ),
        (false, false)
    );

    // Trackpad pixel scroll moves 1:1 exact and clamps cleanly at max_scroll_px = 100.
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            Vec2::new(100.0, 400.0),
            Some(rect),
            None,
            VerticalWheel::Pixels(250.0),
            now,
            b((400.0, 300.0), (0.0, 0.0)),
        ),
        (true, true)
    );
    assert!((ctrl.surface_scroll_px() - 100.0).abs() < 1e-3);
    assert_eq!(ctrl.step_scroll(1.0 / 60.0), (false, false));

    // Single upward pixel delta immediately pulls back from 100 (zero dead-zone overshoot).
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            Vec2::new(100.0, 400.0),
            Some(rect),
            None,
            VerticalWheel::Pixels(-35.0),
            now,
            b((400.0, 300.0), (0.0, 0.0)),
        ),
        (true, true)
    );
    assert!((ctrl.surface_scroll_px() - 65.0).abs() < 1e-3);

    // Discrete line scroll glides crisply and settles to 0 Hz idle.
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            Vec2::new(100.0, 400.0),
            Some(rect),
            None,
            VerticalWheel::Lines(-1.0),
            now,
            b((400.0, 300.0), (0.0, 0.0)),
        ),
        (true, true)
    );
    assert!(ctrl.surface_scroll_px() < 65.0);
    let mut steps = 0;
    loop {
        let (_, anim) = ctrl.step_scroll(1.0 / 60.0);
        steps += 1;
        assert!(steps < 30, "dock scroll should settle briskly");
        if !anim {
            break;
        }
    }
    assert!((ctrl.surface_scroll_px() - (65.0 - DOCK_SURFACE_WHEEL_PX)).abs() < 1e-3);

    // When all surfaces fit (`content <= viewport`), scrolling is consumed without redrawing.
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            Vec2::new(100.0, 400.0),
            Some(rect),
            None,
            VerticalWheel::Lines(3.0),
            now,
            b((150.0, 300.0), (0.0, 0.0)),
        ),
        (true, false)
    );
    assert_eq!(ctrl.surface_scroll_px(), 0.0);

    // Shrinking the list clamps existing scroll cleanly.
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            Vec2::new(100.0, 400.0),
            Some(rect),
            None,
            VerticalWheel::Pixels(200.0),
            now,
            b((600.0, 200.0), (0.0, 0.0)),
        ),
        (true, true)
    );
    assert!((ctrl.surface_scroll_px() - 200.0).abs() < 1e-3);
    ctrl.sync_surface_bounds(DockViewportBounds {
        content_height: 240.0,
        viewport_height: 200.0,
    });
    assert!((ctrl.surface_scroll_px() - 40.0).abs() < 1e-3);
}

#[test]
fn narrow_sub_225px_viewport_resize_keeps_dock_config_valid() {
    let mut ctrl = DockController::new(DockConfig::default());
    let out = OutputId(1);
    let tiny_viewport = (200.0, 600.0);
    let visual_w = effective_dock_width(ctrl.config().width, tiny_viewport.0);
    assert!(visual_w < DOCK_MIN_WIDTH);
    let dock_rect = Rect2D::new(0.0, 0.0, visual_w, 600.0);

    let ev = ctrl.on_mouse_press(
        out,
        Vec2::new(visual_w - 2.0, 200.0),
        tiny_viewport,
        Some(dock_rect),
        None,
        MouseButton::Left,
    );
    assert!(ev.consumed && ctrl.is_resizing());

    // Dragging further left on a tiny 200px viewport must never drop stored width below 180px.
    let _ = ctrl.on_mouse_move(out, Vec2::new(50.0, 200.0), tiny_viewport);
    assert!(ctrl.config().width >= DOCK_MIN_WIDTH);
    assert!(
        ctrl.config().validate().is_ok(),
        "DockConfig must remain valid after tiny-viewport resize: {:?}",
        ctrl.config()
    );
    let _ = ctrl.on_mouse_release(MouseButton::Left);
}

#[test]
fn collect_dock_surfaces_enumerates_tiled_tabs_floating_and_multiple_workspaces() {
    let mut wm = WmState::new();
    let (out, _ws) = wm.add_output("DP-1", (1440.0, 900.0), 1.0);
    let w1 = wm
        .open_window(WindowSpec::new(SurfaceId(1), "shell-1", "term"))
        .unwrap();
    let w2 = wm
        .open_window(WindowSpec::new(SurfaceId(2), "shell-2", "term"))
        .unwrap();
    // Stack w2 into w1's column and enable tabbed mode so one becomes an inactive tab.
    wm.dispatch(WmAction::ConsumeOrExpel(glyph_wm::Side::Left));
    wm.dispatch(WmAction::ToggleTabbed);

    // Add a floating window on workspace 2.
    wm.dispatch(WmAction::CreateWorkspace {
        output: out,
        name: "work".into(),
    });
    let w3 = wm
        .open_window(WindowSpec::new(SurfaceId(3), "repo", "glyph.repo"))
        .unwrap();
    wm.dispatch(WmAction::ToggleFloating);

    let surfaces = collect_dock_surfaces(&wm, out, |w| (w.app_id.to_uppercase(), None));
    assert_eq!(surfaces.len(), 3);
    let ids: Vec<u64> = surfaces.iter().map(|s| s.window_id).collect();
    assert!(ids.contains(&w1.0));
    assert!(ids.contains(&w2.0));
    assert!(ids.contains(&w3.0));
    assert!(
        surfaces.iter().any(|s| s.inactive_tab),
        "inactive tab must still appear in open surfaces list"
    );
    let s3 = surfaces.iter().find(|s| s.window_id == w3.0).unwrap();
    assert!(s3.floating);
    assert!(s3.on_active_workspace);
    let s1 = surfaces.iter().find(|s| s.window_id == w1.0).unwrap();
    assert!(!s1.on_active_workspace);
}

#[test]
fn focus_loss_escape_move_revert_narrow_viewport_and_non_left_capture() {
    let theme = ThemeTokens::dark();
    let mut ctrl = DockController::new(DockConfig::default());
    let out = OutputId(1);
    let viewport = (1440.0, 900.0);
    let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
    let dl = build_dock_sidebar(&DockSidebarModel::default(), (240.0, 900.0), &theme);
    let grip = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:drag_move")
        .unwrap();
    let start = Vec2::new(grip.rect[0] + 20.0, grip.rect[1] + grip.rect[3] * 0.5);

    // Start header move, drag across midpoint to Right, then cancel via Escape -> reverts Left.
    let _ = ctrl.on_mouse_press(
        out,
        start,
        viewport,
        Some(dock_rect),
        Some(&dl),
        MouseButton::Left,
    );
    let _ = ctrl.on_mouse_move(out, Vec2::new(1000.0, start.y), viewport);
    assert_eq!(ctrl.config().side, DockSide::Right);
    assert!(ctrl.cancel_drag_revert());
    assert_eq!(ctrl.config().side, DockSide::Left);
    assert!(!ctrl.is_pointer_active());

    // Blur / focus-loss (`clear_interaction`) ends resize drag keeping & committing new width.
    let _ = ctrl.on_mouse_press(
        out,
        Vec2::new(238.0, 400.0),
        viewport,
        Some(dock_rect),
        None,
        MouseButton::Left,
    );
    let _ = ctrl.on_mouse_move(out, Vec2::new(300.0, 400.0), viewport);
    assert!(ctrl.is_resizing());
    assert_eq!(ctrl.clear_interaction(), (true, true));
    assert!(!ctrl.is_pointer_active());
    assert_eq!(ctrl.config().width, 302.0);

    // Output close clears drag scoped to that output only and reports whether width changed.
    let resized_rect = Rect2D::new(0.0, 0.0, 302.0, 900.0);
    let _ = ctrl.on_mouse_press(
        out,
        Vec2::new(300.0, 400.0),
        viewport,
        Some(resized_rect),
        None,
        MouseButton::Left,
    );
    assert_eq!(ctrl.clear_output(OutputId(99)), (false, false));
    assert!(ctrl.is_pointer_active());
    assert_eq!(ctrl.clear_output(out), (true, false));
    assert!(!ctrl.is_pointer_active());

    let _ = ctrl.on_mouse_press(
        out,
        Vec2::new(300.0, 400.0),
        viewport,
        Some(resized_rect),
        None,
        MouseButton::Left,
    );
    let _ = ctrl.on_mouse_move(out, Vec2::new(340.0, 400.0), viewport);
    assert_eq!(ctrl.clear_output(out), (true, true));
    assert_eq!(ctrl.config().width, 342.0);

    // Right-click inside dock captures press AND matching release so nothing leaks.
    let rc = ctrl.on_mouse_press(
        out,
        Vec2::new(80.0, 200.0),
        viewport,
        Some(dock_rect),
        Some(&dl),
        MouseButton::Right,
    );
    assert!(rc.consumed && ctrl.is_pointer_active());
    assert!(!ctrl.on_mouse_release(MouseButton::Left).consumed);
    assert!(ctrl.on_mouse_release(MouseButton::Right).consumed);
    assert!(!ctrl.is_pointer_active());

    // Narrow viewport caps effective dock width cleanly so windows keep workspace area.
    assert!(effective_dock_width(480.0, 600.0) <= 600.0 * DOCK_MAX_VIEWPORT_FRACTION + 1e-3);
    assert_eq!(provider_kind_badge(None, "firefox"), "FIRE");
    assert_eq!(provider_kind_badge(None, ""), "WIN");
}

#[test]
fn hidden_hit_actions_and_dual_wheel_scroll_work_independently() {
    use glyph_ui::{build_dock_sidebar_with_bounds, DockHiddenTerminalEntry};

    assert_eq!(
        parse_dock_hit_action("dock:attach:stage-123-4"),
        Some(DockAction::AttachHidden("stage-123-4".into()))
    );
    assert_eq!(
        parse_dock_hit_action("dock:kill_hidden:stage-123-4"),
        Some(DockAction::KillHidden("stage-123-4".into()))
    );
    assert_eq!(
        parse_dock_hit_action("dock:toggle_fit_all"),
        Some(DockAction::Wm(WmAction::ToggleFitAllOverview))
    );
    assert_eq!(parse_dock_hit_action("dock:attach:"), None);
    assert_eq!(parse_dock_hit_action("dock:kill_hidden:"), None);

    let theme = ThemeTokens::dark();
    let mut ctrl = DockController::new(DockConfig::default());
    let rect = Rect2D::new(0.0, 0.0, 240.0, 620.0);
    let now = Instant::now();
    let model = DockSidebarModel {
        surfaces: (0..12)
            .map(|i| DockSurfaceEntry {
                window_id: 10 + i,
                workspace_id: 1,
                workspace_name: "1".into(),
                on_active_workspace: true,
                title: format!("open-{i}"),
                kind_badge: "TERM".into(),
                ..DockSurfaceEntry::default()
            })
            .collect(),
        hidden_terminals: (0..10)
            .map(|i| DockHiddenTerminalEntry {
                termd_id: format!("hid-{i}"),
                title: format!("hid-{i}"),
                subtitle: "~/dev".into(),
                ..DockHiddenTerminalEntry::default()
            })
            .collect(),
        ..DockSidebarModel::default()
    };
    let (dl, bounds) = build_dock_sidebar_with_bounds(&model, (240.0, 620.0), &theme);
    assert!(bounds.open_surfaces.max_scroll_px() > 0.0);
    assert!(bounds.hidden_terminals.max_scroll_px() > 0.0);

    let hidden_box = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:hidden_list")
        .expect("hidden_list hit box");
    let open_box = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:surface_list")
        .expect("surface_list hit box");

    // Scrolling over hidden list advances only hidden_scroll.
    let h_pt = Vec2::new(hidden_box.rect[0] + 40.0, hidden_box.rect[1] + 20.0);
    let h_step = 24.0_f32.min(bounds.hidden_terminals.max_scroll_px());
    assert!(h_step > 0.0);
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            h_pt,
            Some(rect),
            Some(&dl),
            VerticalWheel::Pixels(h_step),
            now,
            bounds,
        ),
        (true, true)
    );
    assert!((ctrl.hidden_scroll_px() - h_step).abs() < 1e-3);
    assert_eq!(ctrl.surface_scroll_px(), 0.0);

    // Scrolling over open list advances only surface_scroll.
    let o_pt = Vec2::new(open_box.rect[0] + 40.0, open_box.rect[1] + 20.0);
    let o_step = 30.0_f32.min(bounds.open_surfaces.max_scroll_px());
    assert!(o_step > 0.0);
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            o_pt,
            Some(rect),
            Some(&dl),
            VerticalWheel::Pixels(o_step),
            now,
            bounds,
        ),
        (true, true)
    );
    assert!((ctrl.surface_scroll_px() - o_step).abs() < 1e-3);
    assert!((ctrl.hidden_scroll_px() - h_step).abs() < 1e-3);

    ctrl.sync_hidden_bounds(DockViewportBounds {
        content_height: 60.0,
        viewport_height: bounds.hidden_terminals.viewport_height,
    });
    assert_eq!(ctrl.hidden_scroll_px(), 0.0);

    // Scrolling over an open terminal's hide `×` (`dock:close:<id>`) inside `GROUPS`
    // must still scroll `GROUPS`, never `OTHER WINDOWS`.
    let mut mixed_model = model;
    mixed_model.hidden_terminals[0].open = true;
    mixed_model.hidden_terminals[0].window = Some(DockSurfaceEntry {
        window_id: 77,
        workspace_id: 1,
        workspace_name: "1".into(),
        on_active_workspace: true,
        title: "open-term".into(),
        kind_badge: "TERM".into(),
        focused: true,
        ..DockSurfaceEntry::default()
    });
    let (mixed_dl, mixed_bounds) =
        build_dock_sidebar_with_bounds(&mixed_model, (240.0, 620.0), &theme);
    let close_box = mixed_dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:close:77")
        .expect("open terminal close button inside GROUPS");
    let c_pt = Vec2::new(
        close_box.rect[0] + close_box.rect[2] * 0.5,
        close_box.rect[1] + close_box.rect[3] * 0.5,
    );
    assert_eq!(mixed_dl.hit_test(c_pt.x, c_pt.y), Some("dock:close:77"));
    let mut ctrl2 = DockController::new(DockConfig::default());
    let c_step = 20.0_f32.min(mixed_bounds.hidden_terminals.max_scroll_px());
    assert_eq!(
        ctrl2.on_mouse_wheel_in_dock(
            c_pt,
            Some(rect),
            Some(&mixed_dl),
            VerticalWheel::Pixels(c_step),
            now,
            mixed_bounds,
        ),
        (true, true)
    );
    assert!((ctrl2.hidden_scroll_px() - c_step).abs() < 1e-3);
    assert_eq!(ctrl2.surface_scroll_px(), 0.0);
}

#[test]
fn dock_apps_tab_clicks_hover_cursor_and_wheel_scroll() {
    use glyph_ui::{build_dock_sidebar_with_bounds, DockLiveAppEntry, DockLiveSummary};

    assert_eq!(
        parse_dock_hit_action("dock:tab:workspace"),
        Some(DockAction::SetTab(DockTab::Workspace))
    );
    assert_eq!(
        parse_dock_hit_action("dock:tab:apps"),
        Some(DockAction::SetTab(DockTab::Apps))
    );
    assert_eq!(
        parse_dock_hit_action("dock:app:toggle:arc_stage"),
        Some(DockAction::ToggleLiveApp("arc_stage".into()))
    );
    assert_eq!(
        parse_dock_hit_action("dock:app:keep:arc_stage"),
        Some(DockAction::ToggleKeepLiveApp("arc_stage".into()))
    );
    assert_eq!(
        parse_dock_hit_action("dock:app:unload:arc_stage"),
        Some(DockAction::UnloadLiveApp("arc_stage".into()))
    );
    assert_eq!(parse_dock_hit_action("dock:app:toggle:"), None);
    assert_eq!(parse_dock_hit_action("dock:app:keep:"), None);
    assert_eq!(parse_dock_hit_action("dock:app:unload:"), None);
    assert_eq!(
        parse_dock_hit_action("dock:stream_desk:workstation"),
        Some(DockAction::Host(HostKeyCommand::ConnectRemoteStream(
            "desk://workstation".into(),
        )))
    );
    assert_eq!(
        parse_dock_hit_action("dock:stream_virtual:workstation"),
        Some(DockAction::Host(HostKeyCommand::ConnectRemoteStream(
            "desk://workstation/virtual".into(),
        )))
    );
    assert_eq!(parse_dock_hit_action("dock:stream_desk:"), None);
    assert_eq!(parse_dock_hit_action("dock:stream_virtual:"), None);

    let theme = ThemeTokens::dark();
    let mut ctrl = DockController::new(DockConfig::default());
    let out = OutputId(1);
    let viewport = (1440.0, 900.0);
    let rect = Rect2D::new(0.0, 0.0, 240.0, 480.0);

    let ws_dl = build_dock_sidebar(&DockSidebarModel::default(), (240.0, 480.0), &theme);
    let apps_tab = ws_dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:tab:apps")
        .expect("dock:tab:apps hit box");
    let tab_pt = Vec2::new(
        apps_tab.rect[0] + apps_tab.rect[2] * 0.5,
        apps_tab.rect[1] + apps_tab.rect[3] * 0.5,
    );
    assert_eq!(
        ctrl.hover_cursor(Some(rect), Some(&ws_dl), tab_pt),
        Some(CursorIcon::Pointer)
    );
    let ev = ctrl.on_mouse_press(
        out,
        tab_pt,
        viewport,
        Some(rect),
        Some(&ws_dl),
        MouseButton::Left,
    );
    assert!(ev.consumed && ev.redraw);
    assert!(!ev.config_mutated && !ev.config_committed);
    assert_eq!(ev.actions, vec![DockAction::SetTab(DockTab::Apps)]);
    assert_eq!(ctrl.active_tab(), DockTab::Apps);
    let _ = ctrl.on_mouse_release(MouseButton::Left);

    let apps_model = DockSidebarModel {
        active_tab: DockTab::Apps,
        live_summary: DockLiveSummary {
            live_runtime: true,
            running_count: 10,
            total_count: 10,
            ..DockLiveSummary::default()
        },
        live_apps: (0..10)
            .map(|i| DockLiveAppEntry {
                name: format!("app_{i}"),
                enabled: true,
                hooks: vec!["hud".into()],
                ..DockLiveAppEntry::default()
            })
            .collect(),
        ..DockSidebarModel::default()
    };
    let (apps_dl, bounds) = build_dock_sidebar_with_bounds(&apps_model, (240.0, 480.0), &theme);
    assert!(bounds.live_apps.max_scroll_px() > 0.0);

    // Empty list space inside `dock:app_list` shows default cursor, not pointer.
    let empty_model = DockSidebarModel {
        active_tab: DockTab::Apps,
        ..DockSidebarModel::default()
    };
    let (empty_dl, _) = build_dock_sidebar_with_bounds(&empty_model, (240.0, 480.0), &theme);
    let list_hb = empty_dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:app_list")
        .expect("dock:app_list");
    let list_pt = Vec2::new(list_hb.rect[0] + 20.0, list_hb.rect[1] + 20.0);
    assert_eq!(
        ctrl.hover_cursor(Some(rect), Some(&empty_dl), list_pt),
        Some(CursorIcon::Default)
    );

    // Wheel scroll on Apps tab scrolls only app_scroll.
    let now = Instant::now();
    assert_eq!(
        ctrl.on_mouse_wheel_in_dock(
            Vec2::new(80.0, 220.0),
            Some(rect),
            Some(&apps_dl),
            VerticalWheel::Pixels(74.0),
            now,
            bounds,
        ),
        (true, true)
    );
    assert!((ctrl.app_scroll_px() - 74.0).abs() < 1e-3);
    assert_eq!(ctrl.surface_scroll_px(), 0.0);
    assert_eq!(ctrl.hidden_scroll_px(), 0.0);
    ctrl.sync_app_bounds(DockViewportBounds {
        content_height: 50.0,
        viewport_height: bounds.live_apps.viewport_height,
    });
    assert_eq!(ctrl.app_scroll_px(), 0.0);
}

#[test]
fn dock_config_validate_covers_all_ranged_dock_settings_in_table() {
    let ranged_dock_keys: Vec<&str> = crate::settings::table::SETTINGS
        .iter()
        .filter(|s| s.key.starts_with("dock."))
        .filter(|s| {
            matches!(
                s.kind,
                crate::settings::table::Kind::Float { .. }
                    | crate::settings::table::Kind::Color { .. }
            )
        })
        .map(|s| s.key)
        .collect();
    assert_eq!(
        ranged_dock_keys,
        vec!["dock.width"],
        "update DockConfig::validate when adding new ranged dock.* settings"
    );
    assert!(DockConfig::default().validate().is_ok());
    assert!(DockConfig {
        width: DOCK_MIN_WIDTH - 1.0,
        ..DockConfig::default()
    }
    .validate()
    .is_err());
}

#[test]
fn drawer_slide_glides_between_sidebar_and_collapsed_tab_with_c0_handoff_both_sides() {
    for side in [DockSide::Left, DockSide::Right] {
        let cfg = DockConfig {
            side,
            width: 260.0,
            collapsed: false,
            ..DockConfig::default()
        };
        let mut ctrl = DockController::new(cfg);
        assert!(!ctrl.is_drawer_animating());
        assert_eq!(ctrl.drawer_open_progress(), 1.0);

        // Toggle collapse starts a critically damped glide from 1.0 -> 0.0 with zero overshoot.
        assert!(ctrl.toggle_collapsed());
        assert!(ctrl.is_drawer_animating());
        let mut prev = ctrl.drawer_open_progress();
        let mut saw_sidebar_slide = false;
        let mut saw_tab_slide = false;
        let placed_collapsed = Rect2D::new(
            if side == DockSide::Left {
                0.0
            } else {
                1440.0 - DOCK_COLLAPSED_TAB_SIZE.0
            },
            (900.0 - DOCK_COLLAPSED_TAB_SIZE.1) * 0.5,
            DOCK_COLLAPSED_TAB_SIZE.0,
            DOCK_COLLAPSED_TAB_SIZE.1,
        );
        for _ in 0..60 {
            let (_, anim) = ctrl.step_animations(1.0 / 60.0);
            let p = ctrl.drawer_open_progress();
            assert!(
                p <= prev + 1e-5,
                "{side:?}: drawer must decrease monotonically"
            );
            prev = p;
            if anim {
                match dock_drawer_frame(side, 260.0, (1440.0, 900.0), placed_collapsed, p, true) {
                    DockDrawerFrame::Sidebar { rect, settling } => {
                        assert!(settling);
                        if side == DockSide::Left {
                            assert!(rect.x <= 0.0 && rect.x + rect.width >= 0.0);
                        } else {
                            assert!(rect.x >= 1440.0 - 260.0 && rect.x <= 1440.0);
                        }
                        saw_sidebar_slide = true;
                    }
                    DockDrawerFrame::CollapsedTab { rect, settling } => {
                        assert!(settling);
                        if side == DockSide::Left {
                            assert!(rect.x <= 0.0 && rect.x + rect.width >= 0.0);
                        } else {
                            assert!(
                                rect.x >= 1440.0 - DOCK_COLLAPSED_TAB_SIZE.0 && rect.x <= 1440.0
                            );
                        }
                        saw_tab_slide = true;
                    }
                }
            }
            if !anim {
                break;
            }
        }
        assert!(
            !ctrl.is_drawer_animating(),
            "{side:?}: drawer must settle within 1s"
        );
        assert_eq!(ctrl.drawer_open_progress(), 0.0);
        assert!(
            saw_sidebar_slide && saw_tab_slide,
            "{side:?}: must cross both sidebar and tab phases"
        );

        // Exact C0 continuity at DRAWER_TAB_HANDOFF (0 px visible on both sides).
        let just_above = dock_drawer_frame(
            side,
            260.0,
            (1440.0, 900.0),
            placed_collapsed,
            DRAWER_TAB_HANDOFF + 1e-6,
            true,
        );
        let at_handoff = dock_drawer_frame(
            side,
            260.0,
            (1440.0, 900.0),
            placed_collapsed,
            DRAWER_TAB_HANDOFF,
            true,
        );
        let visible_w = |r: Rect2D| -> f32 {
            let x0 = r.x.max(0.0);
            let x1 = (r.x + r.width).min(1440.0);
            (x1 - x0).max(0.0)
        };
        assert!(visible_w(just_above.rect()) < 0.05);
        assert!(visible_w(at_handoff.rect()) < 0.05);

        // Mid-flight reversal preserves BOTH position AND momentum (velocity-conserving, H2).
        assert!(!ctrl.toggle_collapsed());
        for _ in 0..5 {
            let _ = ctrl.step_animations(1.0 / 60.0);
        }
        let mid_p = ctrl.drawer_open_progress();
        assert!(mid_p > 0.1 && mid_p < 0.9, "mid-expand progress {mid_p}");
        assert!(ctrl.toggle_collapsed());
        assert!((ctrl.drawer_open_progress() - mid_p).abs() < 1e-5);
        // Because velocity is still positive from expanding, 1 frame after reversing toward 0.0
        // the spring rises strictly above what a zero-velocity release from `mid_p` would reach.
        let _ = ctrl.step_animations(1.0 / 60.0);
        let p_after_rev = ctrl.drawer_open_progress();
        let zero_vel_step = glyph_motion::tokens::GLIDE
            .exit
            .sample(mid_p, 0.0, 0.0, 1.0 / 60.0)
            .x;
        assert!(
            p_after_rev > zero_vel_step + 0.01,
            "{side:?}: reversal must conserve upward velocity ({p_after_rev} vs zero-vel {zero_vel_step})"
        );
        for _ in 0..60 {
            if !ctrl.step_animations(1.0 / 60.0).1 {
                break;
            }
        }
        assert!(!ctrl.is_drawer_animating());
        assert_eq!(ctrl.drawer_open_progress(), 0.0);
    }

    // H10 + H9: both `set_config` and clicking `dock:toggle_collapse` engage the drawer spring,
    // and D3: a scroll ease in flight when collapsing snaps cleanly so collapsed tab is idle/cacheable.
    let mut ctrl = DockController::new(DockConfig::default());
    ctrl.start_hidden_scroll_ease_for_test(900.0, 300.0, 3.0, Instant::now());
    assert!(ctrl.is_scroll_animating());
    let mut collapsed_cfg = ctrl.config().clone();
    collapsed_cfg.collapsed = true;
    ctrl.set_config(collapsed_cfg);
    assert!(
        ctrl.is_drawer_animating(),
        "set_config must engage drawer spring (H10)"
    );
    for _ in 0..80 {
        if !ctrl.step_animations(1.0 / 60.0).1 {
            break;
        }
    }
    assert!(!ctrl.is_drawer_animating());
    assert!(
        !ctrl.is_scroll_animating() && !ctrl.is_animating(),
        "D3: collapsing must snap any frozen scroll ease so collapsed dock hits cache"
    );

    let theme = ThemeTokens::dark();
    let tab_dl = build_dock_collapsed_tab(DockSide::Left, false, DOCK_COLLAPSED_TAB_SIZE, &theme);
    let tab_rect = Rect2D::new(
        0.0,
        400.0,
        DOCK_COLLAPSED_TAB_SIZE.0,
        DOCK_COLLAPSED_TAB_SIZE.1,
    );
    let click = ctrl.on_mouse_press(
        OutputId(1),
        Vec2::new(10.0, 420.0),
        (1440.0, 900.0),
        Some(tab_rect),
        Some(&tab_dl),
        MouseButton::Left,
    );
    assert_eq!(click.actions, vec![DockAction::ToggleCollapse]);
    assert!(
        ctrl.is_drawer_animating(),
        "H9: clicking dock:toggle_collapse must engage drawer spring"
    );
}

#[test]
fn list_reconciliation_retains_exiting_ghosts_groups_contiguous_runs_and_reverses_mid_flight() {
    let mut ctrl = DockController::new(DockConfig::default());
    let make_model = |include_children: bool, subset_t1_only: bool| {
        let mut entries = vec![glyph_ui::DockHiddenTerminalEntry {
            termd_id: "local".into(),
            title: "local".into(),
            machine: Some(!include_children),
            ..glyph_ui::DockHiddenTerminalEntry::default()
        }];
        if include_children {
            entries.push(glyph_ui::DockHiddenTerminalEntry {
                termd_id: "default".into(),
                title: "default".into(),
                group: Some(false),
                indented: true,
                ..glyph_ui::DockHiddenTerminalEntry::default()
            });
            for i in 0..3 {
                entries.push(glyph_ui::DockHiddenTerminalEntry {
                    termd_id: format!("default/t{i}"),
                    title: format!("t{i}"),
                    indented: true,
                    ..glyph_ui::DockHiddenTerminalEntry::default()
                });
            }
        } else if subset_t1_only {
            entries.push(glyph_ui::DockHiddenTerminalEntry {
                termd_id: "default/t1".into(),
                title: "t1".into(),
                indented: true,
                ..glyph_ui::DockHiddenTerminalEntry::default()
            });
        }
        DockSidebarModel {
            hidden_terminals: entries,
            ..DockSidebarModel::default()
        }
    };

    // Initial seed starts at rest with reveal == None (no startup pop).
    let mut m0 = make_model(true, false);
    ctrl.reconcile_list_animations(&mut m0, true);
    assert!(!ctrl.is_list_animating());
    assert!(m0.hidden_terminals.iter().all(|e| e.reveal.is_none()));

    // Folding machine retains all 4 disappeared rows as one grouped exiting drawer.
    let mut m1 = make_model(false, false);
    ctrl.reconcile_list_animations(&mut m1, true);
    assert!(ctrl.is_list_animating());
    assert_eq!(m1.hidden_terminals.len(), 5);
    assert!(m1.hidden_terminals[0].reveal.is_none());
    let g0 = m1.hidden_terminals[1]
        .reveal
        .expect("exiting group header")
        .group;
    assert_ne!(g0, 0);
    for row in &m1.hidden_terminals[1..] {
        let rev = row.reveal.expect("exiting ghost");
        assert!(rev.exiting);
        assert_eq!(
            rev.group, g0,
            "contiguous disappeared run must share one drawer group"
        );
    }

    // Step mid-way, then partially reverse ONLY t1 back to live: t1 must get a fresh group ID so
    // it never merges with still-exiting siblings, and must preserve its mid-flight progress.
    for _ in 0..6 {
        let _ = ctrl.step_animations(1.0 / 60.0);
    }
    let mut m_mid = make_model(false, false);
    ctrl.reconcile_list_animations(&mut m_mid, true);
    let mid_prog = m_mid.hidden_terminals[3].reveal.unwrap().progress;
    assert!(mid_prog > 0.05 && mid_prog < 0.95);

    let mut m_rev = make_model(false, true);
    ctrl.reconcile_list_animations(&mut m_rev, true);
    let t1 = m_rev
        .hidden_terminals
        .iter()
        .find(|e| e.termd_id == "default/t1")
        .expect("reversed t1")
        .reveal
        .expect("t1 reversing");
    assert!(!t1.exiting);
    assert!((t1.progress - mid_prog).abs() < 1e-4);
    assert_ne!(
        t1.group, g0,
        "reversed live row must not share group id with still-exiting ghosts"
    );

    // Stepping to rest prunes all exiting ghosts and clears reveal on live rows.
    for _ in 0..60 {
        if !ctrl.step_animations(1.0 / 60.0).1 {
            break;
        }
    }
    let mut m_done = make_model(false, true);
    ctrl.reconcile_list_animations(&mut m_done, true);
    assert!(!ctrl.is_list_animating());
    assert_eq!(m_done.hidden_terminals.len(), 2);
    assert!(m_done.hidden_terminals.iter().all(|e| e.reveal.is_none()));
}

#[test]
fn list_reconciliation_animates_individual_surface_card_enter_and_exit_and_snaps_on_sort_or_tab() {
    let mut ctrl = DockController::new(DockConfig::default());
    let win = |id: u64| DockSurfaceEntry {
        window_id: id,
        workspace_id: 1,
        workspace_name: "1".into(),
        on_active_workspace: true,
        title: format!("win-{id}"),
        kind_badge: "REPO".into(),
        ..DockSurfaceEntry::default()
    };

    let mut m0 = DockSidebarModel {
        surfaces: vec![win(1)],
        ..DockSidebarModel::default()
    };
    ctrl.reconcile_list_animations(&mut m0, true);
    assert!(!ctrl.is_list_animating());

    // Adding cards 2 and 3 together starts both entering in ONE shared drawer group (H25).
    let mut m_add = DockSidebarModel {
        surfaces: vec![win(1), win(2), win(3)],
        ..DockSidebarModel::default()
    };
    ctrl.reconcile_list_animations(&mut m_add, true);
    assert!(ctrl.is_list_animating());
    assert!(m_add.surfaces[0].reveal.is_none());
    let r2 = m_add.surfaces[1].reveal.expect("entering card 2");
    let r3 = m_add.surfaces[2].reveal.expect("entering card 3");
    assert!(!r2.exiting && r2.progress == 0.0 && r2.group != 0);
    assert_eq!(
        r2.group, r3.group,
        "H25: contiguous newly entering rows must share one drawer group"
    );

    for _ in 0..60 {
        if !ctrl.step_animations(1.0 / 60.0).1 {
            break;
        }
    }
    assert!(!ctrl.is_list_animating());

    // Closing card 1 retains it as an exiting ghost until settled; sort cycle snaps (H12).
    let mut m_close = DockSidebarModel {
        surfaces: vec![win(2), win(3)],
        ..DockSidebarModel::default()
    };
    ctrl.reconcile_list_animations(&mut m_close, true);
    assert!(ctrl.is_list_animating());
    assert_eq!(m_close.surfaces.len(), 3);
    assert!(m_close.surfaces[0].reveal.expect("exiting card 1").exiting);

    let mut next_sort = ctrl.config().clone();
    next_sort.group_sort = next_sort.group_sort.next();
    ctrl.set_config(next_sort);
    assert!(
        !ctrl.is_list_animating(),
        "H12: sort change must snap list animations"
    );

    // D4: closing rows while on the Apps tab (or while collapsed) must NOT resurrect stale ghosts
    // on return to Workspace; the list reseeds cleanly at rest.
    let mut m_seed3 = DockSidebarModel {
        surfaces: vec![win(1), win(2), win(3)],
        ..DockSidebarModel::default()
    };
    ctrl.reconcile_list_animations(&mut m_seed3, true);
    ctrl.set_active_tab(DockTab::Apps);
    ctrl.set_active_tab(DockTab::Workspace);
    let mut m_after_apps = DockSidebarModel {
        surfaces: vec![win(2)],
        ..DockSidebarModel::default()
    };
    ctrl.reconcile_list_animations(&mut m_after_apps, true);
    assert!(
        !ctrl.is_list_animating(),
        "D4: tab round-trip must not resurrect stale ghosts"
    );
    assert_eq!(m_after_apps.surfaces.len(), 1);
    assert!(m_after_apps.surfaces[0].reveal.is_none());

    // H11 + D4: collapsing the dock to rest snaps lists & clears seed so reopening shows live rows.
    let mut m_before_collapse = DockSidebarModel {
        surfaces: vec![win(2), win(3)],
        ..DockSidebarModel::default()
    };
    ctrl.reconcile_list_animations(&mut m_before_collapse, true);
    assert!(ctrl.is_list_animating());
    ctrl.toggle_collapsed();
    for _ in 0..80 {
        if !ctrl.step_animations(1.0 / 60.0).1 {
            break;
        }
    }
    assert!(
        !ctrl.is_list_animating(),
        "H11: collapse settle must snap list animations"
    );
    ctrl.toggle_collapsed();
    let mut m_after_reopen = DockSidebarModel {
        surfaces: vec![win(2)],
        ..DockSidebarModel::default()
    };
    ctrl.reconcile_list_animations(&mut m_after_reopen, true);
    assert!(
        !ctrl.is_list_animating(),
        "D4: collapse round-trip must not resurrect closed rows"
    );
    assert_eq!(m_after_reopen.surfaces.len(), 1);
}
