use std::collections::HashMap;
use std::sync::Arc;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use glyph_ui::{build_minimap, MinimapModel, MinimapWorkspace, ThemeTokens, UiDrawList};
use glyph_wm::{
    CameraProjection, Direction, HitTarget, LayerSurfaceId, OutputId, Rect2D, Side, SurfaceId,
    WindowId, WindowSpec, WmAction, WmState, WorkspaceId,
};
use winit::event::{ElementState, MouseScrollDelta};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

use crate::screens::default_camera_for_viewport;
use crate::StageModKey;

use super::*;

impl PointerRouter {
    #[expect(
        clippy::too_many_arguments,
        reason = "the router's inputs, without popups"
    )]
    pub(crate) fn route_motion(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        titlebar_height: f32,
    ) -> PointerMotionResult {
        self.route_motion_with_popups(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            hud_layers,
            &[],
            titlebar_height,
            Modifiers::default(),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the router's inputs, without popups"
    )]
    pub(crate) fn route_button(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, UiDrawList>,
        titlebar_height: f32,
        button: MouseButton,
        pressed: bool,
    ) -> PointerButtonResult {
        self.route_button_with_popups(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            hud_layers,
            &[],
            title_bars,
            titlebar_height,
            button,
            pressed,
            Modifiers::default(),
        )
    }
}

fn match_wm_keybind(code: KeyCode, mods: Modifiers, wm_mod: StageModKey) -> Option<HostKeyCommand> {
    crate::keybinds::KeybindRegistry::default_for(wm_mod).lookup_command(code, mods)
}

fn super_only() -> Modifiers {
    Modifiers {
        super_key: true,
        ..Modifiers::default()
    }
}

fn super_shift() -> Modifiers {
    Modifiers {
        super_key: true,
        shift: true,
        ..Modifiers::default()
    }
}

#[test]
fn wm_keymap_covers_all_niri_and_3d_bindings() {
    assert_eq!(
        match_wm_keybind(KeyCode::ArrowLeft, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::ArrowRight, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::MoveDir(Direction::Right)))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::BracketLeft, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::PivotWindow {
            dir: Side::Left
        }))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::BracketRight, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::PivotWindow {
            dir: Side::Right
        }))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Equal, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ContentZoomIn)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Equal, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::ContentZoomIn)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::NumpadAdd, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ContentZoomIn)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Minus, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ContentZoomOut)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Minus, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::ContentZoomOut)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::NumpadSubtract, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ContentZoomOut)
    );
    assert_eq!(
        match_wm_keybind(
            KeyCode::Equal,
            Modifiers {
                ctrl: true,
                super_key: true,
                ..Modifiers::default()
            },
            StageModKey::Super
        ),
        Some(HostKeyCommand::Wm(WmAction::EqualizeSplits))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyR, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::CycleWidthPreset {
            forward: true
        }))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyR, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::CycleWidthPreset {
            forward: false
        }))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyF, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleFullWidth))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyF, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleFloating))
    );
    // Mod+V is no longer aliased to ToggleFloating so macOS Cmd+V maps cleanly to Paste.
    assert_ne!(
        match_wm_keybind(KeyCode::KeyV, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleFloating))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyE, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleTabbed))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Enter, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleFullscreen))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyO, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleOverview))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyG, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleFitAllOverview))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyD, super_only(), StageModKey::Super),
        Some(HostKeyCommand::SplitTerminalVertical)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyD, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::SplitTerminalHorizontal)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyO, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::AddOutputWindow)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyP, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleProjection))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Digit3, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::ToggleProjection))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyT, super_only(), StageModKey::Super),
        Some(HostKeyCommand::SpawnTerminal)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyN, super_only(), StageModKey::Super),
        Some(HostKeyCommand::AddOutputWindow)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyM, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::MoveFocusedToOutput {
            forward: true,
        }))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyB, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ToggleDock)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyB, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::SpawnRepoScene)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyW, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::CloseFocused))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Digit1, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(0)))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Digit9, super_only(), StageModKey::Super),
        Some(HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(8)))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Digit0, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ContentZoomReset)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Numpad0, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ContentZoomReset)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Digit0, super_shift(), StageModKey::Super),
        Some(HostKeyCommand::ResetCamera)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Backslash, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ToggleDock)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyM, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ToggleMinimap)
    );
    assert_eq!(
        match_wm_keybind(KeyCode::Comma, super_only(), StageModKey::Super),
        Some(HostKeyCommand::ToggleSettings)
    );
    // Plain keys without Super are never intercepted as WM bindings.
    assert_eq!(
        match_wm_keybind(KeyCode::KeyW, Modifiers::default(), StageModKey::Super),
        None
    );
}

#[test]
fn wall_muscle_memory_aliases_and_palette_binds() {
    for wm_mod in [StageModKey::Super, StageModKey::CtrlAlt] {
        let m = match wm_mod {
            StageModKey::Super => super_only(),
            StageModKey::CtrlAlt => Modifiers {
                ctrl: true,
                alt: true,
                ..Modifiers::default()
            },
        };
        assert_eq!(
            match_wm_keybind(KeyCode::KeyE, m, wm_mod),
            Some(HostKeyCommand::Wm(WmAction::ToggleTabbed)),
            "KeyE under {wm_mod:?}"
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyT, m, wm_mod),
            Some(HostKeyCommand::SpawnTerminal),
            "KeyT under {wm_mod:?}"
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyN, m, wm_mod),
            Some(HostKeyCommand::AddOutputWindow),
            "KeyN under {wm_mod:?}"
        );
        for code in [KeyCode::KeyB, KeyCode::Backslash] {
            assert_eq!(
                match_wm_keybind(code, m, wm_mod),
                Some(HostKeyCommand::ToggleDock),
                "{code:?} under {wm_mod:?}"
            );
        }
        for code in [KeyCode::Digit3, KeyCode::KeyP] {
            assert_eq!(
                match_wm_keybind(code, m, wm_mod),
                Some(HostKeyCommand::Wm(WmAction::ToggleProjection))
            );
        }
        for code in [KeyCode::KeyK, KeyCode::Space] {
            assert_eq!(
                match_wm_keybind(code, m, wm_mod),
                Some(HostKeyCommand::TogglePalette)
            );
        }
    }
}

#[test]
fn modifier_tracker_handles_fast_super_tap_twin_keys_and_blur_cleanup() {
    let mut tracker = ModifierTracker::new();
    // Fast SuperLeft press arrives BEFORE ModifiersChanged -> Super+T matches immediately!
    tracker.on_key_event(
        PhysicalKey::Code(KeyCode::SuperLeft),
        &Key::Named(NamedKey::Super),
        true,
    );
    let mods = tracker.modifiers();
    assert!(mods.super_key);
    assert_eq!(
        match_wm_keybind(KeyCode::KeyT, mods, StageModKey::Super),
        Some(HostKeyCommand::SpawnTerminal)
    );

    // Twin SuperRight press + SuperLeft release keeps super_key held until both release.
    tracker.on_key_event(
        PhysicalKey::Code(KeyCode::SuperRight),
        &Key::Named(NamedKey::Super),
        true,
    );
    tracker.on_modifiers_changed(ModifiersState::SUPER);
    tracker.on_key_event(
        PhysicalKey::Code(KeyCode::SuperLeft),
        &Key::Named(NamedKey::Super),
        false,
    );
    assert!(tracker.modifiers().super_key);

    // Releasing the last held Super clears super_key even before ModifiersChanged(empty).
    tracker.on_key_event(
        PhysicalKey::Code(KeyCode::SuperRight),
        &Key::Named(NamedKey::Super),
        false,
    );
    assert!(!tracker.modifiers().super_key);

    // Blur (`Focused(false)`) clears both physical codes and winit modifier state cleanly.
    tracker.on_key_event(
        PhysicalKey::Code(KeyCode::ControlLeft),
        &Key::Named(NamedKey::Control),
        true,
    );
    tracker.on_modifiers_changed(ModifiersState::CONTROL | ModifiersState::ALT);
    assert!(tracker.alt_key());
    tracker.clear();
    assert_eq!(tracker.modifiers(), Modifiers::default());
    assert!(!tracker.alt_key());
}

#[test]
fn ctrl_alt_mod_requires_exact_chord() {
    let ctrl_alt = Modifiers {
        ctrl: true,
        alt: true,
        ..Modifiers::default()
    };
    let ctrl_alt_shift = Modifiers {
        shift: true,
        ..ctrl_alt
    };
    assert_eq!(
        match_wm_keybind(KeyCode::ArrowLeft, ctrl_alt, StageModKey::CtrlAlt),
        Some(HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)))
    );
    assert_eq!(
        match_wm_keybind(KeyCode::ArrowLeft, ctrl_alt_shift, StageModKey::CtrlAlt),
        Some(HostKeyCommand::Wm(WmAction::MoveDir(Direction::Left)))
    );
    // Super alone does nothing under Ctrl+Alt, and Ctrl+Alt does nothing under Super.
    assert_eq!(
        match_wm_keybind(KeyCode::KeyN, super_only(), StageModKey::CtrlAlt),
        None
    );
    assert_eq!(
        match_wm_keybind(KeyCode::KeyN, ctrl_alt, StageModKey::Super),
        None
    );
    // Ctrl alone, Alt alone, or Ctrl+Alt+Super never match Ctrl+Alt.
    for m in [
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        Modifiers {
            alt: true,
            ..Modifiers::default()
        },
        Modifiers {
            super_key: true,
            ..ctrl_alt
        },
    ] {
        assert_eq!(
            match_wm_keybind(KeyCode::KeyN, m, StageModKey::CtrlAlt),
            None
        );
    }
    assert!(wm_chord_held(ctrl_alt, StageModKey::CtrlAlt));
    assert!(!wm_chord_held(ctrl_alt, StageModKey::Super));
}

#[test]
fn key_parts_carry_w3c_logical_key_and_physical_code() {
    use winit::keyboard::SmolStr;

    // Ctrl+[ : winit hands ESC as text; the logical key stays "[" on press and release.
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let bracket = Key::Character(SmolStr::new("["));
    let press = key_parts_to_surface_input(
        PhysicalKey::Code(KeyCode::BracketLeft),
        &bracket,
        Some("\u{1b}"),
        ElementState::Pressed,
        true,
        ctrl,
    );
    assert_eq!(
        press,
        SurfaceInput::Key {
            key: "[".to_owned(),
            code: Some("BracketLeft".to_owned()),
            text: Some("[".to_owned()),
            pressed: true,
            repeat: true,
            mods: ctrl,
        }
    );
    let release = key_parts_to_surface_input(
        PhysicalKey::Code(KeyCode::BracketLeft),
        &bracket,
        None,
        ElementState::Released,
        true,
        ctrl,
    );
    assert!(matches!(
        release,
        SurfaceInput::Key { ref key, text: None, pressed: false, repeat: false, .. } if key == "["
    ));

    let enter = key_parts_to_surface_input(
        PhysicalKey::Code(KeyCode::Enter),
        &Key::Named(NamedKey::Enter),
        Some("\r"),
        ElementState::Pressed,
        false,
        Modifiers::default(),
    );
    assert!(matches!(
        enter,
        SurfaceInput::Key { ref key, ref code, text: None, .. }
            if key == "Enter" && code.as_deref() == Some("Enter")
    ));

    let space = key_parts_to_surface_input(
        PhysicalKey::Code(KeyCode::Space),
        &Key::Named(NamedKey::Space),
        Some(" "),
        ElementState::Pressed,
        false,
        Modifiers::default(),
    );
    assert!(matches!(
        space,
        SurfaceInput::Key { ref key, ref text, .. } if key == " " && text.as_deref() == Some(" ")
    ));

    // A modifier key's own press reports itself held; Super is the web's Meta.
    let meta = key_parts_to_surface_input(
        PhysicalKey::Code(KeyCode::SuperLeft),
        &Key::Named(NamedKey::Super),
        None,
        ElementState::Pressed,
        false,
        Modifiers::default(),
    );
    assert!(matches!(
        meta,
        SurfaceInput::Key { ref key, ref code, mods, .. }
            if key == "Meta" && code.as_deref() == Some("MetaLeft") && mods.super_key
    ));
    let ctrl_up = key_parts_to_surface_input(
        PhysicalKey::Code(KeyCode::ControlLeft),
        &Key::Named(NamedKey::Control),
        None,
        ElementState::Released,
        false,
        ctrl,
    );
    assert!(matches!(ctrl_up, SurfaceInput::Key { mods, .. } if !mods.ctrl));
}

#[test]
fn pointer_router_hits_hud_first_and_emits_pointer_leave_on_transition() {
    let mut wm = WmState::new();
    let viewport = (1600.0, 1000.0);
    let (out_id, ws_id) = wm.add_output("out-1", viewport, 1.0);
    let s1 = SurfaceId(10);
    let s2 = SurfaceId(20);
    let w1 = wm
        .open_window(WindowSpec::new(s1, "term-1", "glyph.terminal"))
        .expect("open w1");
    let w2 = wm
        .open_window(WindowSpec::new(s2, "term-2", "glyph.terminal"))
        .expect("open w2");

    let theme = ThemeTokens::default();
    let bar_dl = build_minimap(
        &MinimapModel {
            workspaces: vec![MinimapWorkspace {
                workspace_id: ws_id.0,
                name: "1".to_owned(),
                active: true,
                view_offset: 0.0,
                view_width: viewport.0,
                ..MinimapWorkspace::default()
            }],
            ..MinimapModel::default()
        },
        (viewport.0, 28.0),
        &theme,
    );
    let bar_height = bar_dl.size.1;
    let hud = vec![HudHitRegion {
        layer_id: LayerSurfaceId(99),
        rect: Rect2D::new(0.0, 0.0, viewport.0, bar_height),
        draw_list: Arc::new(bar_dl),
    }];
    let cam = default_camera_for_viewport(viewport);
    let mut router = PointerRouter::new();

    // 1. Move onto window 1 content area.
    let win1_pose = wm.windows[&w1].pose;
    let win1_bounds = wm.windows[&w1].bounds;
    let pt_on_w1 = Vec2::new(
        win1_pose.translation.x + win1_bounds.width * 0.5,
        -win1_pose.translation.y + theme.titlebar_height + 50.0,
    );
    let m1 = router.route_motion(
        out_id,
        pt_on_w1,
        viewport,
        &cam,
        &wm,
        &hud,
        theme.titlebar_height,
    );
    assert_eq!(m1.owner, Some(HoverOwner::WindowSurface(w1, s1)));
    assert_eq!(m1.surface_events.len(), 1);
    assert!(matches!(
        m1.surface_events[0],
        (s, SurfaceInput::PointerMotion { .. }) if s == s1
    ));

    // 2. Move onto window 2 content area -> must emit PointerLeave for s1 and PointerMotion for s2.
    let win2_pose = wm.windows[&w2].pose;
    let win2_bounds = wm.windows[&w2].bounds;
    let pt_on_w2 = Vec2::new(
        win2_pose.translation.x + win2_bounds.width * 0.5,
        -win2_pose.translation.y + theme.titlebar_height + 50.0,
    );
    let m2 = router.route_motion(
        out_id,
        pt_on_w2,
        viewport,
        &cam,
        &wm,
        &hud,
        theme.titlebar_height,
    );
    assert_eq!(m2.owner, Some(HoverOwner::WindowSurface(w2, s2)));
    assert_eq!(m2.surface_events.len(), 2);
    assert_eq!(m2.surface_events[0], (s1, SurfaceInput::PointerLeave));
    assert!(matches!(
        m2.surface_events[1],
        (s, SurfaceInput::PointerMotion { .. }) if s == s2
    ));

    // 3. Move onto top HUD minimap workspace strip -> HUD wins and emits PointerLeave for s2!
    let ws_hit_id = format!("minimap:ws:{}", ws_id.0);
    let ws_hb = hud[0]
        .draw_list
        .hit_boxes
        .iter()
        .find(|hb| hb.id == ws_hit_id)
        .expect("minimap must emit minimap:ws:<id> hitbox");
    let ws_center = Vec2::new(
        ws_hb.rect[0] + ws_hb.rect[2] * 0.5,
        ws_hb.rect[1] + ws_hb.rect[3] * 0.5,
    );
    let m_hud = router.route_motion(
        out_id,
        ws_center,
        viewport,
        &cam,
        &wm,
        &hud,
        theme.titlebar_height,
    );
    assert_eq!(m_hud.owner, Some(HoverOwner::HudLayer(LayerSurfaceId(99))));
    assert_eq!(m_hud.hud_hit_box, Some(ws_hit_id));
    assert_eq!(m_hud.surface_events, vec![(s2, SurfaceInput::PointerLeave)]);

    // 4. Clicking the workspace pill produces SwitchWorkspace action.
    let empty_titlebars = HashMap::new();
    let click = router.route_button(
        out_id,
        ws_center,
        viewport,
        &cam,
        &wm,
        &hud,
        &empty_titlebars,
        theme.titlebar_height,
        MouseButton::Left,
        true,
    );
    assert_eq!(click.wm_action, Some(WmAction::SwitchWorkspace(ws_id)));
    assert_eq!(
        parse_hud_hit_action("toggle_projection"),
        Some(WmAction::ToggleProjection)
    );
    assert_eq!(
        parse_hud_hit_action("toggle_overview"),
        Some(WmAction::ToggleOverview)
    );
    assert_eq!(
        parse_hud_hit_action("minimap:ws:5"),
        Some(WmAction::SwitchWorkspace(WorkspaceId(5)))
    );
    assert_eq!(
        parse_hud_hit_action("minimap:track:5"),
        Some(WmAction::SwitchWorkspace(WorkspaceId(5)))
    );
    assert_eq!(
        parse_hud_hit_action("minimap:label:5"),
        Some(WmAction::SwitchWorkspace(WorkspaceId(5)))
    );
    assert_eq!(
        parse_hud_hit_action("minimap:win:7"),
        Some(WmAction::FocusWindow(WindowId(7)))
    );
    assert_eq!(
        parse_hud_hit_action("titlebar:pin:12"),
        Some(WmAction::ToggleFloatPin(WindowId(12)))
    );
    assert_eq!(
        parse_hud_hit_action("tab:9"),
        Some(WmAction::FocusWindow(WindowId(9)))
    );
}

#[test]
fn alt_orbit_drag_switches_to_perspective_and_clamps_pitch() {
    let mut cam = default_camera_for_viewport((1600.0, 1000.0));
    assert_eq!(cam.projection, CameraProjection::Ortho);
    apply_alt_orbit_drag(&mut cam, Vec2::new(100.0, 10_000.0));
    assert_eq!(cam.projection, CameraProjection::Perspective);
    assert!(cam.yaw < 0.0);
    assert!((cam.pitch - MAX_PITCH_RAD).abs() < 1e-5);
}

#[test]
fn output_anchor_camera_frames_windows_below_top_bar_without_double_scroll() {
    let mut wm = WmState::new();
    let viewport = (1600.0, 1000.0);
    let (out_id, _ws_id) = wm.add_output("out-1", viewport, 1.0);
    wm.dispatch(WmAction::AddLayerSurface {
        output: out_id,
        surface: SurfaceId(1),
        layer: glyph_wm::LayerZ::Top,
        anchor: glyph_wm::LayerAnchor::TOP_BAR,
        size: (0.0, 28.0),
        margin: [0.0; 4],
        exclusive_zone: 28.0,
        keyboard: glyph_wm::KeyboardInteractivity::None,
    });
    let w1 = wm
        .open_window(WindowSpec::new(SurfaceId(10), "t1", "glyph.terminal"))
        .expect("w1");
    wm.dispatch(WmAction::ToggleFullWidth);
    let _w2 = wm
        .open_window(WindowSpec::new(SurfaceId(11), "t2", "glyph.terminal"))
        .expect("w2");
    wm.dispatch(WmAction::ToggleFullWidth);
    let w3 = wm
        .open_window(WindowSpec::new(SurfaceId(12), "t3", "glyph.terminal"))
        .expect("w3");
    wm.dispatch(WmAction::ToggleFullWidth);
    // Settle WM view_offset via WmState::tick (single scroll owner).
    for _ in 0..120 {
        if !wm.tick(0.05) {
            break;
        }
    }
    // Default `CameraPan`: camera pans to `target_view_offset` while windows stay fixed in world X.
    let wa = wm.working_area(out_id);
    let (target, zoom) =
        crate::camera_framing::compute_ortho_camera(&wm, out_id, viewport, wa, false, 0.55);
    let mut cam = default_camera_for_viewport(viewport);
    cam.target = target;
    cam.zoom = zoom;
    // Active third window must land cleanly inside the viewport and below the 28px top bar.
    let win3 = &wm.windows[&w3];
    let ray = cam.screen_ray(Vec2::new(viewport.0 * 0.6, 120.0), viewport);
    let hit = wm.hit_test_ray(out_id, ray);
    assert_eq!(hit.target, HitTarget::Window(w3));
    assert!(
        -win3.pose.translation.y >= 28.0,
        "tiled window top ({}) must stay below 28px status bar",
        -win3.pose.translation.y
    );
    let win1 = &wm.windows[&w1];
    assert!(win1.pose.translation.x < win3.pose.translation.x);

    // Switching to `RowSlide` slides windows left by `-view_offset` while camera stays at anchor.
    let mut rs_cfg = wm.config();
    rs_cfg.navigation_mode = glyph_wm::NavigationMode::RowSlide;
    wm.apply_config(rs_cfg);
    let (rs_target, rs_zoom) =
        crate::camera_framing::compute_ortho_camera(&wm, out_id, viewport, wa, false, 0.55);
    cam.target = rs_target;
    cam.zoom = rs_zoom;
    let ray_rs = cam.screen_ray(Vec2::new(viewport.0 * 0.6, 120.0), viewport);
    assert_eq!(
        wm.hit_test_ray(out_id, ray_rs).target,
        HitTarget::Window(w3)
    );
}

#[test]
fn pointer_router_captures_drag_across_window_boundary_until_release() {
    let mut wm = WmState::new();
    let viewport = (1600.0, 1000.0);
    let (out_id, _ws_id) = wm.add_output("out-1", viewport, 1.0);
    let s1 = SurfaceId(10);
    let w1 = wm
        .open_window(WindowSpec::new(s1, "repo", "glyph.repo"))
        .expect("w1");
    let cam = default_camera_for_viewport(viewport);
    let mut router = PointerRouter::new();
    let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

    let p = wm.windows[&w1].pose.translation;
    let b = wm.windows[&w1].bounds;
    let inside = Vec2::new(p.x + b.width * 0.5, -p.y + 80.0);
    let press = router.route_button(
        out_id,
        inside,
        viewport,
        &cam,
        &wm,
        &[],
        &empty_tbs,
        24.0,
        MouseButton::Left,
        true,
    );
    assert_eq!(press.focus_window, Some(w1));

    // Drag far outside window bounds (into the outer margin past w1): motion still routes to
    // captured surface s1 with no PointerLeave.
    let outside = Vec2::new(viewport.0 - 2.0, viewport.1 - 2.0);
    let drag = router.route_motion(out_id, outside, viewport, &cam, &wm, &[], 24.0);
    assert!(matches!(
        drag.surface_events.as_slice(),
        [(s, SurfaceInput::PointerMotion { .. })] if *s == s1
    ));

    // Release outside: delivers paired PointerButton(false) then PointerLeave to s1.
    let release = router.route_button(
        out_id,
        outside,
        viewport,
        &cam,
        &wm,
        &[],
        &empty_tbs,
        24.0,
        MouseButton::Left,
        false,
    );
    assert_eq!(release.surface_events.len(), 2);
    assert!(matches!(
        release.surface_events[0],
        (s, SurfaceInput::PointerButton { pressed: false, .. }) if s == s1
    ));
    assert_eq!(release.surface_events[1], (s1, SurfaceInput::PointerLeave));
}

#[test]
fn overhanging_popup_hit_region_wins_over_neighbor_window_slab() {
    let mut wm = WmState::new();
    let viewport = (1600.0, 1000.0);
    let (out_id, _ws_id) = wm.add_output("out-1", viewport, 1.0);
    let s1 = SurfaceId(10);
    let s2 = SurfaceId(20);
    let w1 = wm
        .open_window(WindowSpec::new(s1, "win-1", "glyph.wayland"))
        .expect("open w1");
    let _w2 = wm
        .open_window(WindowSpec::new(s2, "win-2", "glyph.wayland"))
        .expect("open w2");
    let cam = default_camera_for_viewport(viewport);
    let mut router = PointerRouter::new();
    let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let w1_pose = wm.windows[&w1].pose;
    let w1_bounds = wm.windows[&w1].bounds;

    // Popup anchored on w1 extending 150px past w1's right edge over w2.
    let popup = PopupHitRegion {
        window: w1,
        surface: s1,
        content_rect: Rect2D::new(w1_bounds.width - 20.0, 40.0, 170.0, 120.0),
    };
    let overhang_screen = Vec2::new(
        w1_pose.translation.x + w1_bounds.width + 60.0,
        -w1_pose.translation.y + 24.0 + 80.0,
    );
    let m = router.route_motion_with_popups(
        out_id,
        overhang_screen,
        viewport,
        &cam,
        &wm,
        &[],
        &[popup],
        24.0,
        Modifiers::default(),
    );
    assert_eq!(m.owner, Some(HoverOwner::WindowSurface(w1, s1)));
    assert!(matches!(
        m.surface_events.as_slice(),
        [(s, SurfaceInput::PointerMotion { x, y, .. })]
            if *s == s1 && (*x - (w1_bounds.width + 60.0)).abs() < 1.0 && (*y - 80.0).abs() < 1.0
    ));
    let click = router.route_button_with_popups(
        out_id,
        overhang_screen,
        viewport,
        &cam,
        &wm,
        &[],
        &[popup],
        &empty_tbs,
        24.0,
        MouseButton::Left,
        true,
        Modifiers::default(),
    );
    assert_eq!(click.focus_window, Some(w1));
    assert!(matches!(
        click.surface_events.as_slice(),
        [(s, SurfaceInput::PointerButton { pressed: true, .. })] if *s == s1
    ));
}

#[test]
fn modifier_tracker_resolves_macos_option_as_alt_per_side() {
    use crate::live_config::MacosOptionAsAlt;
    use term_session::OptionAsAlt;
    use winit::keyboard::{Key, NamedKey, PhysicalKey};

    let mut tracker = ModifierTracker::new();
    assert_eq!(
        tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Both, false),
        OptionAsAlt::Auto
    );

    tracker.on_key_event(
        PhysicalKey::Code(KeyCode::AltLeft),
        &Key::Named(NamedKey::Alt),
        true,
    );
    assert_eq!(
        tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Both, true),
        OptionAsAlt::True
    );
    assert_eq!(
        tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Left, true),
        OptionAsAlt::True
    );
    assert_eq!(
        tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Right, true),
        OptionAsAlt::False
    );
    assert_eq!(
        tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::None, true),
        OptionAsAlt::False
    );

    tracker.on_key_event(
        PhysicalKey::Code(KeyCode::AltLeft),
        &Key::Named(NamedKey::Alt),
        false,
    );
    tracker.on_key_event(
        PhysicalKey::Code(KeyCode::AltRight),
        &Key::Named(NamedKey::Alt),
        true,
    );
    assert_eq!(
        tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Left, true),
        OptionAsAlt::False
    );
    assert_eq!(
        tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Right, true),
        OptionAsAlt::True
    );
}

#[test]
fn logical_scroll_delta_normalizes_retina_pixel_delta_by_scale_factor() {
    use winit::dpi::PhysicalPosition;

    let line = MouseScrollDelta::LineDelta(1.5, -3.0);
    assert_eq!(logical_scroll_delta(line, 1.0), (1.5, -3.0));
    assert_eq!(logical_scroll_delta(line, 2.0), (1.5, -3.0));

    // Same logical gesture produces 2x physical pixels on a 2.0x Retina output and must
    // normalize to the exact same logical scroll units as 1.0x.
    let phys_1x = MouseScrollDelta::PixelDelta(PhysicalPosition::new(24.0, -48.0));
    let phys_2x = MouseScrollDelta::PixelDelta(PhysicalPosition::new(48.0, -96.0));
    assert_eq!(logical_scroll_delta(phys_1x, 1.0), (1.0, -2.0));
    assert_eq!(logical_scroll_delta(phys_2x, 2.0), (1.0, -2.0));

    // Invalid / non-positive scale falls back safely to 1.0.
    assert_eq!(logical_scroll_delta(phys_1x, 0.0), (1.0, -2.0));
    assert_eq!(logical_scroll_delta(phys_1x, f32::NAN), (1.0, -2.0));
}
