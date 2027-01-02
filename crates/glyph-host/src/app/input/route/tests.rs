//! Precedence tables for keyboard and pointer routing, including the odd cases: a swallowed
//! key's release, an event after focus loss cleared a drag, and overlays that overlap.

use glyph_port::Modifiers;
use glyph_wm::WmAction;
use winit::keyboard::KeyCode;

use super::*;
use crate::input::HostKeyCommand;

fn press(code: KeyCode) -> KeyView {
    KeyView {
        pressed: true,
        code: Some(code),
        ..KeyView::default()
    }
}

fn release(code: KeyCode) -> KeyView {
    KeyView {
        pressed: false,
        code: Some(code),
        ..KeyView::default()
    }
}

fn bind(v: KeyView) -> KeyView {
    KeyView {
        keybind: Some(HostKeyCommand::Wm(WmAction::FocusFirst)),
        ..v
    }
}

#[test]
fn key_precedence_table() {
    use KeyRoute as R;
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let esc = press(KeyCode::Escape);
    let cases: Vec<(&str, KeyView, KeyRoute)> = vec![
        ("plain typing reaches the window", press(KeyCode::KeyA), R::Focused),
        ("a plain release reaches the window", release(KeyCode::KeyA), R::Focused),
        (
            "recording takes the press before any keybind",
            KeyView { settings_recording: true, ..bind(press(KeyCode::KeyH)) },
            R::SettingsRecord,
        ),
        (
            "recording takes a swallowed key's release too",
            KeyView { settings_recording: true, swallowed: true, ..release(KeyCode::KeyH) },
            R::SettingsRecord,
        ),
        (
            "the palette outranks recording",
            KeyView { settings_recording: true, palette_open: true, ..press(KeyCode::KeyH) },
            R::Palette,
        ),
        (
            "a swallowed key's release goes nowhere, even with the palette open",
            KeyView { swallowed: true, palette_open: true, ..release(KeyCode::KeyH) },
            R::ReleaseSwallowed,
        ),
        (
            "the inline editor takes presses before keybinds",
            KeyView { settings_editing_text: true, ..bind(press(KeyCode::KeyH)) },
            R::SettingsEdit,
        ),
        (
            "the inline editor drops releases",
            KeyView { settings_editing_text: true, ..release(KeyCode::KeyH) },
            R::SettingsEdit,
        ),
        ("Escape disarms a kill first", KeyView { kill_armed: true, dock_dragging: true, window_dragging: true, settings_open: true, ..esc.clone() }, R::CancelKillArm),
        ("then cancels a dock drag", KeyView { dock_dragging: true, window_dragging: true, ..esc.clone() }, R::CancelDockDrag),
        ("then a window drag", KeyView { window_dragging: true, settings_open: true, ..esc.clone() }, R::CancelWindowDrag),
        ("then closes Viewer before Guide and Settings", KeyView { viewer_open: true, guide_open: true, settings_open: true, ..bind(esc.clone()) }, R::ViewerEscape),
        ("then closes Guide before Settings", KeyView { guide_open: true, settings_open: true, ..bind(esc.clone()) }, R::GuideEscape),
        ("then backs out of Settings", KeyView { settings_open: true, ..bind(esc.clone()) }, R::SettingsEscape),
        (
            "Ctrl+Escape in Settings is a chord, not a back-out",
            KeyView { settings_open: true, mods: ctrl, ..bind(esc.clone()) },
            R::Keybind(HostKeyCommand::Wm(WmAction::FocusFirst)),
        ),
        (
            "Escape with the palette open goes to the palette",
            KeyView { guide_open: true, settings_open: true, palette_open: true, ..esc.clone() },
            R::Palette,
        ),
        (
            "a keybind outranks the palette",
            KeyView { palette_open: true, ..bind(press(KeyCode::KeyH)) },
            R::Keybind(HostKeyCommand::Wm(WmAction::FocusFirst)),
        ),
        (
            "a keybind outranks Guide navigation",
            KeyView { guide_open: true, guide_key: true, ..bind(press(KeyCode::KeyH)) },
            R::Keybind(HostKeyCommand::Wm(WmAction::FocusFirst)),
        ),
        (
            "a keybind outranks Settings search",
            KeyView { settings_search_key: true, ..bind(press(KeyCode::KeyH)) },
            R::Keybind(HostKeyCommand::Wm(WmAction::FocusFirst)),
        ),
        (
            "a repeat of the kill chord does nothing",
            KeyView { repeat: true, keybind: Some(HostKeyCommand::KillFocused), ..press(KeyCode::KeyQ) },
            R::IgnoreCommandRepeat,
        ),
        (
            "Viewer outranks Guide and Settings search for handled keys",
            KeyView { viewer_open: true, viewer_key: true, guide_open: true, guide_key: true, settings_search_key: true, ..press(KeyCode::ArrowDown) },
            R::Viewer,
        ),
        (
            "Guide outranks Settings search for handled keys",
            KeyView { guide_open: true, guide_key: true, settings_search_key: true, ..press(KeyCode::ArrowDown) },
            R::Guide,
        ),
        (
            "the palette takes keys over Guide",
            KeyView { guide_open: true, guide_key: true, palette_open: true, ..press(KeyCode::ArrowDown) },
            R::Palette,
        ),
        (
            "Settings search takes unbound typing",
            KeyView { settings_search_key: true, ..press(KeyCode::KeyA) },
            R::SettingsSearch,
        ),
        (
            "the palette takes unbound typing over Settings search",
            KeyView { settings_search_key: true, palette_open: true, ..press(KeyCode::KeyA) },
            R::Palette,
        ),
        (
            "the palette swallows releases it never saw pressed",
            KeyView { palette_open: true, ..release(KeyCode::KeyA) },
            R::Palette,
        ),
        (
            "the spawn modal takes presses while open",
            KeyView { spawn_modal_open: true, ..press(KeyCode::KeyA) },
            R::SpawnModal,
        ),
        (
            "the spawn modal swallows pre-held releases it never saw pressed",
            KeyView { spawn_modal_open: true, ..release(KeyCode::KeyA) },
            R::SpawnModal,
        ),
        (
            "a repeat of a swallowed key does not leak",
            KeyView { repeat: true, swallowed: true, ..press(KeyCode::KeyA) },
            R::IgnoreSwallowedRepeat,
        ),
        (
            "after focus loss cleared the swallowed set, the chord key's release reaches the window",
            release(KeyCode::KeyH),
            R::Focused,
        ),
    ];
    for (what, view, want) in cases {
        assert_eq!(route_key(&view).0, want, "{what}");
    }
}

#[test]
fn a_held_key_repeats_only_into_the_window_that_got_the_press() {
    use KeyRoute as R;
    let repeat = |moved: bool| KeyView {
        repeat: true,
        focus_moved_since_press: moved,
        ..press(KeyCode::KeyD)
    };
    assert_eq!(route_key(&repeat(false)).0, R::Focused);
    assert_eq!(route_key(&repeat(true)).0, R::IgnoreMovedRepeat);
    let first_press = KeyView {
        focus_moved_since_press: true,
        ..press(KeyCode::KeyD)
    };
    assert_eq!(
        route_key(&first_press).0,
        R::Focused,
        "a fresh press goes to the new window"
    );
    let release = KeyView {
        focus_moved_since_press: true,
        ..release(KeyCode::KeyD)
    };
    assert_eq!(route_key(&release).0, R::Focused);
}

#[test]
fn a_window_that_got_a_press_gets_the_release_whatever_opened_since() {
    let held = KeyView {
        focused_has_press: true,
        ..release(KeyCode::ControlLeft)
    };
    let opened: [(&str, KeyView); 4] = [
        (
            "palette",
            KeyView {
                palette_open: true,
                ..held.clone()
            },
        ),
        (
            "spawn modal",
            KeyView {
                spawn_modal_open: true,
                ..held.clone()
            },
        ),
        (
            "settings editor",
            KeyView {
                settings_open: true,
                settings_editing_text: true,
                ..held.clone()
            },
        ),
        (
            "a repeat Stage took",
            KeyView {
                swallowed: true,
                ..held.clone()
            },
        ),
    ];
    for (what, view) in opened {
        assert_eq!(route_key(&view).0, KeyRoute::Focused, "{what}");
        let not_the_windows = KeyView {
            focused_has_press: false,
            ..view
        };
        assert_ne!(route_key(&not_the_windows).0, KeyRoute::Focused, "{what}");
    }
}

#[test]
fn only_moving_and_resizing_repeat_their_command() {
    use glyph_wm::Direction;
    let cases = [
        (
            HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)),
            true,
        ),
        (
            HostKeyCommand::Wm(WmAction::MoveDir(Direction::Right)),
            true,
        ),
        (
            HostKeyCommand::Wm(WmAction::CycleWidthPreset { forward: true }),
            true,
        ),
        (
            HostKeyCommand::Wm(WmAction::ResizeFocusedCoupled {
                dx_px: 48.0,
                dy_px: 0.0,
            }),
            true,
        ),
        (
            HostKeyCommand::Wm(WmAction::PivotWindow {
                dir: glyph_wm::Side::Left,
            }),
            false,
        ),
        (HostKeyCommand::Wm(WmAction::EqualizeSplits), false),
        (HostKeyCommand::SpawnTerminal, false),
        (HostKeyCommand::KillFocused, false),
        (HostKeyCommand::TogglePalette, false),
        (HostKeyCommand::Wm(WmAction::CloseFocused), false),
        (HostKeyCommand::Wm(WmAction::ToggleFullscreen), false),
        (HostKeyCommand::ContentZoomIn, true),
        (HostKeyCommand::ContentZoomOut, true),
        (HostKeyCommand::ContentZoomReset, false),
        (HostKeyCommand::Copy, false),
        (HostKeyCommand::Paste, false),
    ];
    for (cmd, repeats) in cases {
        assert_eq!(command_repeats(&cmd), repeats, "{cmd:?}");
        let held = KeyView {
            repeat: true,
            keybind: Some(cmd.clone()),
            ..press(KeyCode::KeyN)
        };
        let want = if repeats {
            KeyRoute::Keybind(cmd.clone())
        } else {
            KeyRoute::IgnoreCommandRepeat
        };
        assert_eq!(route_key(&held).0, want, "{cmd:?}");
    }
}

#[test]
fn only_non_modifier_presses_outside_the_palette_dismiss_a_notice() {
    assert!(route_key(&press(KeyCode::KeyA)).1);
    assert!(route_key(&bind(press(KeyCode::KeyH))).1);
    assert!(!route_key(&press(KeyCode::ShiftLeft)).1);
    assert!(!route_key(&release(KeyCode::KeyA)).1);
    let palette = KeyView {
        palette_open: true,
        ..press(KeyCode::KeyA)
    };
    assert!(!route_key(&palette).1);
    let recording = KeyView {
        settings_recording: true,
        ..press(KeyCode::KeyA)
    };
    assert!(
        !route_key(&recording).1,
        "recording returns before the dismiss"
    );
}

fn left_press() -> ButtonView {
    ButtonView {
        pressed: true,
        left: true,
        has_screen: true,
        ..ButtonView::default()
    }
}

fn left_release() -> ButtonView {
    ButtonView {
        pressed: false,
        ..left_press()
    }
}

#[test]
fn button_precedence_table() {
    use ButtonStage as S;
    let cases: Vec<(&str, ButtonView, Vec<ButtonStage>)> = vec![
        (
            "a click on the canvas",
            left_press(),
            vec![S::DockPress, S::DragPress, S::Router],
        ),
        (
            "a plain release",
            left_release(),
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::Router,
            ],
        ),
        (
            "the palette is modal",
            ButtonView {
                palette_open: true,
                viewer_here: true,
                guide_here: true,
                settings_here: true,
                over_template: true,
                ..left_press()
            },
            vec![S::Palette],
        ),
        (
            "Viewer is offered the press before Guide, Settings and overlays beneath it",
            ButtonView {
                viewer_here: true,
                guide_here: true,
                settings_here: true,
                over_template: true,
                over_perf_hud: true,
                ..left_press()
            },
            vec![S::ViewerPress, S::GuidePress, S::SettingsPress, S::Template],
        ),
        (
            "Ctrl/Cmd+Click checks terminal links before window drag and router",
            ButtonView {
                link_click_candidate: true,
                ..left_press()
            },
            vec![S::DockPress, S::TerminalLinkClick, S::DragPress, S::Router],
        ),
        (
            "captured terminal link click swallows left release cleanly",
            ButtonView {
                link_click_captured: true,
                ..left_release()
            },
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::TerminalLinkRelease,
            ],
        ),
        (
            "Guide is offered the press before Settings and overlays beneath it",
            ButtonView {
                guide_here: true,
                settings_here: true,
                over_template: true,
                over_perf_hud: true,
                ..left_press()
            },
            vec![S::GuidePress, S::SettingsPress, S::Template],
        ),
        (
            "Settings is offered the press before the overlays beneath it",
            ButtonView {
                settings_here: true,
                over_template: true,
                over_perf_hud: true,
                ..left_press()
            },
            vec![S::SettingsPress, S::Template],
        ),
        (
            "a template card is above the PerfHud",
            ButtonView {
                over_template: true,
                over_perf_hud: true,
                ..left_press()
            },
            vec![S::Template],
        ),
        (
            "the PerfHud is above the dock",
            ButtonView {
                over_perf_hud: true,
                ..left_press()
            },
            vec![S::PerfHud],
        ),
        (
            "a release over a card still goes to the card",
            ButtonView {
                over_template: true,
                ..left_release()
            },
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::Template,
            ],
        ),
        (
            "a captured card takes its release wherever the pointer is",
            ButtonView {
                overlay_captured: true,
                dock_pointer_active: true,
                window_dragging: true,
                ..left_release()
            },
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::OverlayCaptureRelease,
            ],
        ),
        (
            "a right release does not end a card capture",
            ButtonView {
                overlay_captured: true,
                left: false,
                ..left_release()
            },
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::Router,
            ],
        ),
        (
            "the dock ends its drag on release before a window drag does",
            ButtonView {
                dock_pointer_active: true,
                window_dragging: true,
                ..left_release()
            },
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::DockRelease,
                S::DragRelease,
                S::Router,
            ],
        ),
        (
            "Alt+press starts an orbit after the dock declines",
            ButtonView {
                alt: true,
                ..left_press()
            },
            vec![S::DockPress, S::OrbitStart],
        ),
        (
            "Super+Alt+press bypasses orbit so terminals receive block selection drag",
            ButtonView {
                alt: true,
                super_key: true,
                ..left_press()
            },
            vec![S::DockPress, S::DragPress, S::Router],
        ),
        (
            "Shift+Alt+press bypasses orbit so terminals receive Shift-bypass selection",
            ButtonView {
                alt: true,
                shift: true,
                ..left_press()
            },
            vec![S::DockPress, S::DragPress, S::Router],
        ),
        (
            "the orbit's release ends it, Alt held or not",
            ButtonView {
                orbiting: true,
                ..left_release()
            },
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::OrbitEnd,
            ],
        ),
        (
            "Alt+release without an orbit falls through",
            ButtonView {
                alt: true,
                ..left_release()
            },
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::Router,
            ],
        ),
        (
            "a press on a popup is not a window drag",
            ButtonView {
                over_popup: true,
                ..left_press()
            },
            vec![S::DockPress, S::Router],
        ),
        (
            "a closed output takes no window input",
            ButtonView {
                has_screen: false,
                ..left_press()
            },
            vec![S::DockPress],
        ),
        (
            "after focus loss cleared the drags and captures, a release reaches the windows",
            left_release(),
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::Router,
            ],
        ),
    ];
    for (what, view, want) in cases {
        assert_eq!(route_button(&view), want, "{what}");
    }
}

#[test]
fn motion_precedence_table() {
    use MotionStage as S;
    let base = MotionView::default();
    let cases: Vec<(&str, MotionView, Vec<MotionStage>)> = vec![
        ("plain hover", base, vec![S::Hover]),
        (
            "the palette freezes hover",
            MotionView {
                palette_open: true,
                window_dragging: true,
                ..base
            },
            vec![S::Palette],
        ),
        (
            "a Viewer capture outranks Guide, Settings, and every drag",
            MotionView {
                viewer_here: true,
                viewer_captured: true,
                viewer_open: true,
                guide_here: true,
                guide_captured: true,
                guide_open: true,
                settings_here: true,
                settings_captured: true,
                settings_open: true,
                orbiting_here: true,
                ..base
            },
            vec![
                S::ViewerCapture,
                S::GuideCapture,
                S::SettingsCapture,
                S::Orbit,
            ],
        ),
        (
            "a Guide capture outranks Settings capture and every drag",
            MotionView {
                guide_here: true,
                guide_captured: true,
                guide_open: true,
                settings_here: true,
                settings_captured: true,
                settings_open: true,
                orbiting_here: true,
                ..base
            },
            vec![S::GuideCapture, S::SettingsCapture, S::Orbit],
        ),
        (
            "a Settings capture is offered the move before every drag",
            MotionView {
                settings_here: true,
                settings_captured: true,
                settings_open: true,
                orbiting_here: true,
                ..base
            },
            vec![S::SettingsCapture, S::Orbit],
        ),
        (
            "a Settings capture on another output is not",
            MotionView {
                settings_captured: true,
                settings_open: true,
                ..base
            },
            vec![S::Hover],
        ),
        (
            "an orbit outranks a dock drag",
            MotionView {
                orbiting_here: true,
                dock_pointer_active: true,
                ..base
            },
            vec![S::Orbit],
        ),
        (
            "a dock drag outranks a window drag",
            MotionView {
                dock_pointer_active: true,
                window_dragging: true,
                ..base
            },
            vec![S::DockDrag],
        ),
        (
            "a window drag crossing Settings keeps the pointer",
            MotionView {
                window_dragging: true,
                settings_here: true,
                settings_open: true,
                ..base
            },
            vec![S::WindowDrag],
        ),
        (
            "hovering Viewer comes before Guide, Settings and window hover",
            MotionView {
                viewer_here: true,
                viewer_open: true,
                guide_here: true,
                guide_open: true,
                settings_here: true,
                settings_open: true,
                ..base
            },
            vec![S::ViewerHover, S::GuideHover, S::SettingsHover, S::Hover],
        ),
        (
            "hovering Guide comes before Settings and window hover",
            MotionView {
                guide_here: true,
                guide_open: true,
                settings_here: true,
                settings_open: true,
                ..base
            },
            vec![S::GuideHover, S::SettingsHover, S::Hover],
        ),
        (
            "hovering Settings comes before window hover",
            MotionView {
                settings_here: true,
                settings_open: true,
                ..base
            },
            vec![S::SettingsHover, S::Hover],
        ),
    ];
    for (what, view, want) in cases {
        assert_eq!(route_motion(&view), want, "{what}");
    }
}

#[test]
fn wheel_precedence_table() {
    use WheelStage as S;
    let base = WheelView {
        has_screen: true,
        ..WheelView::default()
    };
    let cases: Vec<(&str, WheelView, Vec<WheelStage>)> = vec![
        ("plain scroll", base, vec![S::Dock, S::Router]),
        (
            "the palette consumes the wheel exclusively",
            WheelView {
                palette_open: true,
                settings_here: true,
                ..base
            },
            vec![S::Palette],
        ),
        (
            "Viewer scrolls before Guide, Settings and Dock",
            WheelView {
                viewer_here: true,
                guide_here: true,
                settings_here: true,
                alt: true,
                ..base
            },
            vec![S::Viewer, S::Guide, S::Settings, S::Dock, S::AltZoom],
        ),
        (
            "Guide scrolls before Settings and Dock",
            WheelView {
                guide_here: true,
                settings_here: true,
                alt: true,
                ..base
            },
            vec![S::Guide, S::Settings, S::Dock, S::AltZoom],
        ),
        (
            "Settings scrolls first",
            WheelView {
                settings_here: true,
                alt: true,
                ..base
            },
            vec![S::Settings, S::Dock, S::AltZoom],
        ),
        (
            "the dock scrolls before Alt zooms",
            WheelView { alt: true, ..base },
            vec![S::Dock, S::AltZoom],
        ),
        (
            "no window, no router",
            WheelView {
                has_screen: false,
                ..base
            },
            vec![S::Dock],
        ),
    ];
    for (what, view, want) in cases {
        assert_eq!(route_wheel(&view), want, "{what}");
    }
}

#[test]
fn ui_text_chords_route_before_keybinds_and_settings_edit() {
    let cmd = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        ..Modifiers::default()
    };

    // macOS Cmd+V in Settings inline editor pastes instead of triggering a WM keybind or literal edit.
    let v = KeyView {
        ui_text_focused: true,
        settings_editing_text: true,
        mods: cmd,
        keybind: Some(HostKeyCommand::Paste),
        ..press(KeyCode::KeyV)
    };
    assert_eq!(
        route_key_for_os(&v, true).0,
        KeyRoute::UiTextEdit(UiTextChord::Paste)
    );
    assert!(route_key_for_os(&v, true).0.swallows_press());

    // macOS Cmd+Backspace clears the UI text field.
    let clear = KeyView {
        ui_text_focused: true,
        palette_open: true,
        mods: cmd,
        ..press(KeyCode::Backspace)
    };
    assert_eq!(
        route_key_for_os(&clear, true).0,
        KeyRoute::UiTextEdit(UiTextChord::ClearLine)
    );

    // Linux Ctrl+C / Ctrl+V / Ctrl+X and Ctrl+Shift+C all hit UiTextEdit in focused UI inputs.
    for (code, mods, kb, want) in [
        (KeyCode::KeyC, ctrl, None, UiTextChord::Copy),
        (
            KeyCode::KeyC,
            ctrl_shift,
            Some(HostKeyCommand::Copy),
            UiTextChord::Copy,
        ),
        (KeyCode::KeyV, ctrl, None, UiTextChord::Paste),
        (KeyCode::KeyX, ctrl, None, UiTextChord::Cut),
        (KeyCode::KeyU, ctrl, None, UiTextChord::ClearLine),
    ] {
        let view = KeyView {
            ui_text_focused: true,
            mods,
            keybind: kb,
            ..press(code)
        };
        assert_eq!(route_key_for_os(&view, false).0, KeyRoute::UiTextEdit(want));
    }

    // Settings keybind recording STILL takes priority over UiTextEdit so Copy/Paste can be rebound.
    let rec = KeyView {
        settings_recording: true,
        ui_text_focused: true,
        mods: cmd,
        keybind: Some(HostKeyCommand::Copy),
        ..press(KeyCode::KeyC)
    };
    assert_eq!(route_key_for_os(&rec, true).0, KeyRoute::SettingsRecord);
}

#[test]
fn the_context_menu_and_rename_prompt_take_keys_before_anything_under_them() {
    use KeyRoute as R;
    let esc = press(KeyCode::Escape);
    let menu = |v: KeyView| KeyView {
        context_menu_open: true,
        ..v
    };
    let rename = |v: KeyView| KeyView {
        palette_open: true,
        rename_open: true,
        ui_text_focused: true,
        ..v
    };
    let cases: Vec<(&str, KeyView, KeyRoute)> = vec![
        (
            "the menu takes typing: nothing reaches the window",
            menu(press(KeyCode::KeyA)),
            R::ContextMenu,
        ),
        (
            "the menu takes a bound chord too",
            menu(bind(press(KeyCode::KeyH))),
            R::ContextMenu,
        ),
        (
            "Escape closes the menu before it disarms a kill or ends a drag",
            menu(KeyView {
                kill_armed: true,
                dock_dragging: true,
                window_dragging: true,
                ..esc.clone()
            }),
            R::ContextMenu,
        ),
        (
            "the menu takes a copy chord: there is no text field under it",
            menu(KeyView {
                ui_text_focused: true,
                keybind: Some(HostKeyCommand::Copy),
                ..press(KeyCode::KeyC)
            }),
            R::ContextMenu,
        ),
        (
            "a key the menu took keeps its release",
            menu(KeyView {
                swallowed: true,
                ..release(KeyCode::ArrowDown)
            }),
            R::ReleaseSwallowed,
        ),
        (
            "the release of a key pressed before the menu opened goes where its press did",
            menu(release(KeyCode::KeyA)),
            R::Focused,
        ),
        (
            "Escape in the rename prompt cancels it before disarming a kill",
            rename(KeyView {
                kill_armed: true,
                dock_dragging: true,
                ..esc.clone()
            }),
            R::Palette,
        ),
        (
            "typing goes to the rename prompt, not the window",
            rename(press(KeyCode::KeyA)),
            R::Palette,
        ),
        (
            "Enter goes to the rename prompt",
            rename(press(KeyCode::Enter)),
            R::Palette,
        ),
        (
            "paste in the rename prompt is the prompt's",
            rename(KeyView {
                keybind: Some(HostKeyCommand::Paste),
                ..press(KeyCode::KeyV)
            }),
            R::UiTextEdit(UiTextChord::Paste),
        ),
        (
            "the palette (not the rename prompt) keeps the group-stop Escape order",
            KeyView {
                palette_open: true,
                kill_armed: true,
                ..esc
            },
            R::CancelKillArm,
        ),
    ];
    for (what, view, want) in cases {
        assert_eq!(route_key(&view).0, want, "{what}");
        if want == R::ContextMenu {
            assert!(want.swallows_press(), "{what}: its release must not leak");
        }
    }
}

fn right_press() -> ButtonView {
    ButtonView {
        pressed: true,
        right: true,
        has_screen: true,
        ..ButtonView::default()
    }
}

#[test]
fn a_right_click_opens_the_menu_unless_the_program_or_the_wm_owns_it() {
    use ButtonStage as S;
    let opens = vec![S::DockPress, S::ContextMenuOpen];
    let passes = vec![S::DockPress, S::DragPress, S::Router];
    let body = |reports_mouse: bool| ButtonView {
        over_terminal_body: true,
        terminal_reports_mouse: reports_mouse,
        ..right_press()
    };
    let cases: Vec<(&str, ButtonView, Vec<ButtonStage>)> = vec![
        (
            "a title bar",
            ButtonView {
                over_title_bar: true,
                ..right_press()
            },
            opens.clone(),
        ),
        (
            "a title bar even when its program reports the mouse",
            ButtonView {
                over_title_bar: true,
                terminal_reports_mouse: true,
                ..right_press()
            },
            opens.clone(),
        ),
        (
            "a terminal body without mouse reports",
            body(false),
            opens.clone(),
        ),
        (
            "a terminal body whose program asked for mouse reports: the program's",
            body(true),
            passes.clone(),
        ),
        (
            "Shift takes it back from the program",
            ButtonView {
                shift: true,
                ..body(true)
            },
            opens.clone(),
        ),
        (
            "the WM chord's right press resizes",
            ButtonView {
                wm_chord: true,
                ..body(false)
            },
            passes.clone(),
        ),
        (
            "over a Wayland popup: the popup's",
            ButtonView {
                over_popup: true,
                ..body(false)
            },
            vec![S::DockPress, S::Router],
        ),
        (
            "a non-terminal body (no spot): the app's",
            right_press(),
            passes.clone(),
        ),
        (
            "a left press on a title bar is a focus or drag, never the menu",
            ButtonView {
                over_title_bar: true,
                ..left_press()
            },
            vec![S::DockPress, S::DragPress, S::Router],
        ),
        (
            "a right release never opens it",
            ButtonView {
                pressed: false,
                over_title_bar: true,
                ..right_press()
            },
            vec![
                S::ViewerRelease,
                S::GuideRelease,
                S::SettingsRelease,
                S::Router,
            ],
        ),
        (
            "Settings under the pointer takes the press first",
            ButtonView {
                settings_here: true,
                over_title_bar: true,
                ..right_press()
            },
            vec![S::SettingsPress, S::DockPress, S::ContextMenuOpen],
        ),
    ];
    for (what, view, want) in cases {
        assert_eq!(route_button(&view), want, "{what}");
    }
}

#[test]
fn the_open_context_menu_is_modal_for_buttons_motion_and_wheel() {
    use ButtonStage as S;
    let open = ButtonView {
        context_menu_open: true,
        over_template: true,
        over_perf_hud: true,
        dock_pointer_active: true,
        window_dragging: true,
        ..left_press()
    };
    assert_eq!(
        route_button(&open),
        vec![S::ContextMenu],
        "a press anywhere is the menu's"
    );
    assert_eq!(
        route_button(&ButtonView {
            pressed: false,
            ..open
        }),
        vec![S::ContextMenu]
    );
    // After a press closed it, that press's release is still the menu's: no orphan release
    // reaches the window (or a mouse-reporting program) under it.
    let captured = ButtonView {
        context_release_captured: true,
        ..left_release()
    };
    assert_eq!(route_button(&captured), vec![S::ContextMenu]);
    assert_eq!(
        route_button(&ButtonView {
            pressed: true,
            ..captured
        }),
        vec![S::DockPress, S::DragPress, S::Router],
        "a capture only holds a release"
    );
    assert_eq!(
        route_button(&ButtonView {
            palette_open: true,
            ..open
        }),
        vec![S::Palette],
        "the palette (rename prompt) outranks it"
    );

    let motion = MotionView {
        context_menu_open: true,
        window_dragging: true,
        dock_pointer_active: true,
        ..MotionView::default()
    };
    assert_eq!(route_motion(&motion), vec![MotionStage::ContextMenu]);
    let wheel = WheelView {
        context_menu_open: true,
        has_screen: true,
        alt: true,
        ..WheelView::default()
    };
    assert!(route_wheel(&wheel).is_empty());
}

#[test]
fn captured_key_routing_passes_everything_except_release_chord_above_escape_branches() {
    use KeyRoute as R;

    let release_chord = KeyView {
        input_captured: true,
        is_capture_toggle: true,
        kill_armed: true,
        dock_dragging: true,
        window_dragging: true,
        ..press(KeyCode::Escape)
    };
    assert_eq!(
        route_key(&release_chord).0,
        R::Keybind(HostKeyCommand::ToggleInputCapture),
        "release chord must outrank CancelKillArm, CancelDockDrag, and CancelWindowDrag even when rebound to Escape"
    );

    let release_repeat = KeyView {
        repeat: true,
        ..release_chord.clone()
    };
    assert_eq!(
        route_key(&release_repeat).0,
        R::IgnoreCommandRepeat,
        "holding the release chord must not repeat-toggle capture"
    );

    // Every other keybind, bare Escape, and modifier goes straight to the captured surface.
    let captured_keybind = KeyView {
        input_captured: true,
        keybind: Some(HostKeyCommand::TogglePalette),
        ..press(KeyCode::KeyK)
    };
    assert_eq!(route_key(&captured_keybind).0, R::Focused);

    let captured_escape = KeyView {
        input_captured: true,
        kill_armed: true,
        dock_dragging: true,
        window_dragging: true,
        ..press(KeyCode::Escape)
    };
    assert_eq!(route_key(&captured_escape).0, R::Focused);

    // Swallowed entry chord (e.g. Mod+Enter auto-capture) still suppresses Enter repeats/release.
    let entry_repeat = KeyView {
        input_captured: true,
        repeat: true,
        swallowed: true,
        ..press(KeyCode::Enter)
    };
    assert_eq!(route_key(&entry_repeat).0, R::IgnoreSwallowedRepeat);
    let entry_release = KeyView {
        input_captured: true,
        swallowed: true,
        ..release(KeyCode::Enter)
    };
    assert_eq!(route_key(&entry_release).0, R::ReleaseSwallowed);
}

#[test]
fn macos_quit_and_hide_pass_through_when_captured_and_beat_modals_when_uncaptured() {
    use KeyRoute as R;

    for (code, cmd) in [
        (KeyCode::KeyQ, HostKeyCommand::QuitStage),
        (KeyCode::KeyH, HostKeyCommand::HideStage),
    ] {
        // Captured on macOS: QuitStage (Cmd+Q) and HideStage (Cmd+H) go to the remote stream.
        let captured = KeyView {
            input_captured: true,
            mods: Modifiers {
                super_key: true,
                ..Modifiers::default()
            },
            keybind: Some(cmd.clone()),
            ..press(code)
        };
        assert_eq!(
            route_key_for_os(&captured, true).0,
            R::Focused,
            "{cmd:?} must route to remote stream when capture is active"
        );

        // Uncaptured on macOS: works over context menu, spawn modal, Settings text edit,
        // rename prompt, UI text inputs, and palette.
        let base_uncaptured = KeyView {
            mods: Modifiers {
                super_key: true,
                ..Modifiers::default()
            },
            keybind: Some(cmd.clone()),
            ..press(code)
        };
        for (label, view) in [
            (
                "context_menu",
                KeyView {
                    context_menu_open: true,
                    ..base_uncaptured.clone()
                },
            ),
            (
                "spawn_modal",
                KeyView {
                    spawn_modal_open: true,
                    ..base_uncaptured.clone()
                },
            ),
            (
                "settings_editing_text",
                KeyView {
                    settings_open: true,
                    settings_editing_text: true,
                    ui_text_focused: true,
                    ..base_uncaptured.clone()
                },
            ),
            (
                "palette_rename",
                KeyView {
                    palette_open: true,
                    rename_open: true,
                    ui_text_focused: true,
                    ..base_uncaptured.clone()
                },
            ),
        ] {
            assert_eq!(
                route_key_for_os(&view, true).0,
                R::Keybind(cmd.clone()),
                "{cmd:?} must work when uncaptured even over {label}"
            );
        }

        // Repeat press does not re-trigger QuitStage/HideStage.
        let repeat = KeyView {
            repeat: true,
            context_menu_open: true,
            ..base_uncaptured.clone()
        };
        assert_eq!(route_key_for_os(&repeat, true).0, R::IgnoreCommandRepeat);

        // Settings keybind recording still records Cmd+Q / Cmd+H.
        let recording = KeyView {
            settings_open: true,
            settings_recording: true,
            ..base_uncaptured
        };
        assert_eq!(route_key_for_os(&recording, true).0, R::SettingsRecord);
    }
}

#[test]
fn captured_pointer_routing_bypasses_stage_orbit_drag_context_menu_dock_and_zoom() {
    let btn = ButtonView {
        pressed: true,
        left: true,
        right: true,
        alt: true,
        over_title_bar: true,
        over_perf_hud: true,
        over_template: true,
        link_click_candidate: true,
        has_screen: true,
        captured_surface: true,
        ..ButtonView::default()
    };
    assert_eq!(route_button(&btn), vec![ButtonStage::CapturedSurface]);

    let motion = MotionView {
        orbiting_here: true,
        dock_pointer_active: true,
        window_dragging: true,
        captured_surface: true,
        ..MotionView::default()
    };
    assert_eq!(route_motion(&motion), vec![MotionStage::CapturedSurface]);

    let wheel = WheelView {
        alt: true,
        has_screen: true,
        captured_surface: true,
        ..WheelView::default()
    };
    assert_eq!(route_wheel(&wheel), vec![WheelStage::CapturedSurface]);

    // When a modal opens, palette/context/spawn still win if set.
    assert_eq!(
        route_button(&ButtonView {
            palette_open: true,
            ..btn
        }),
        vec![ButtonStage::Palette]
    );
}
