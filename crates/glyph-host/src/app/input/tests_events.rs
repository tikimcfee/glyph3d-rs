//! Unit tests for Wayland output scaling, acquire-hold discrete input classification, and
//! focused key/IME redraw scheduling.

use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use glyph_wm::{SplitPlacement, WmAction};

use super::{wayland_output_size, window_event_acquire_retry_input, AcquireRetryInput};
use crate::app::control::tests::{private_dir, test_app};
use crate::providers::HostProvider;
use crate::screens::physical_to_logical;

#[test]
fn a_scale_change_alone_changes_the_size_wayland_clients_see() {
    let physical = (2560, 1600);
    assert_eq!(
        wayland_output_size(physical_to_logical(physical, 1.0)),
        (2560, 1600)
    );
    assert_eq!(
        wayland_output_size(physical_to_logical(physical, 2.0)),
        (1280, 800)
    );
    assert_eq!(
        wayland_output_size(physical_to_logical(physical, 1.5)),
        (1707, 1067)
    );
    assert_eq!(wayland_output_size((0.2, 0.0)), (1, 1));
}

#[test]
fn acquire_retry_input_accepts_discrete_window_input_and_rejects_cursor_motion_and_blur() {
    use winit::dpi::PhysicalPosition;
    use winit::event::{
        DeviceId, ElementState, Ime, MouseButton as WinitMouseButton, MouseScrollDelta, Touch,
        TouchPhase, WindowEvent,
    };

    // Discrete user input targeting the window triggers a single recovery retry.
    for ev in [
        WindowEvent::Focused(true),
        WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state: ElementState::Pressed,
            button: WinitMouseButton::Left,
        },
        WindowEvent::MouseWheel {
            device_id: DeviceId::dummy(),
            delta: MouseScrollDelta::LineDelta(0.0, 1.0),
            phase: TouchPhase::Moved,
        },
        WindowEvent::Ime(Ime::Commit("x".to_owned())),
        WindowEvent::Touch(Touch {
            device_id: DeviceId::dummy(),
            phase: TouchPhase::Started,
            location: PhysicalPosition::new(10.0, 10.0),
            force: None,
            id: 1,
        }),
        WindowEvent::PinchGesture {
            device_id: DeviceId::dummy(),
            delta: 0.1,
            phase: TouchPhase::Started,
        },
    ] {
        assert!(
            window_event_acquire_retry_input(&ev).triggers_retry(),
            "discrete window input {ev:?} must trigger acquire recovery retry"
        );
    }
    assert!(AcquireRetryInput::Key {
        pressed: true,
        repeat: false,
    }
    .triggers_retry());

    // Passive pointer motion, blur/leave, empty IME, releases, repeats, and non-started touch
    // phases MUST NOT trigger recovery retries (preventing 1000 Hz cursor-sweep stalls or
    // double-firing on press+release).
    for ev in [
        WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(50.0, 50.0),
        },
        WindowEvent::CursorLeft {
            device_id: DeviceId::dummy(),
        },
        WindowEvent::Focused(false),
        WindowEvent::CloseRequested,
        WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state: ElementState::Released,
            button: WinitMouseButton::Left,
        },
        WindowEvent::Ime(Ime::Commit(String::new())),
        WindowEvent::Touch(Touch {
            device_id: DeviceId::dummy(),
            phase: TouchPhase::Moved,
            location: PhysicalPosition::new(12.0, 12.0),
            force: None,
            id: 1,
        }),
        WindowEvent::PinchGesture {
            device_id: DeviceId::dummy(),
            delta: 0.1,
            phase: TouchPhase::Moved,
        },
    ] {
        assert!(
            !window_event_acquire_retry_input(&ev).triggers_retry(),
            "non-discrete or release/blur event {ev:?} must NOT trigger acquire retry"
        );
    }
    assert!(!AcquireRetryInput::Key {
        pressed: true,
        repeat: true,
    }
    .triggers_retry());
    assert!(!AcquireRetryInput::Key {
        pressed: false,
        repeat: false,
    }
    .triggers_retry());
    assert!(!AcquireRetryInput::ModifiersChanged.triggers_retry());
}

#[test]
fn focused_key_and_ime_do_not_unconditionally_mark_redraw_but_selection_clear_and_cells_do() {
    use std::time::{Duration, Instant};

    use crate::providers::terminal::{MockSent, TerminalProvider, DEFAULT_CELL_SIZE};
    use term_cells::Screen;
    use term_session::Role;

    let dir = private_dir("focused-key-no-unconditional-redraw");
    let mut app = test_app(&dir.0);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a = app.wm.outputs[&out_a].active_workspace;
    let (out_b, _ws_b) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.register_test_output(out_b, (1280, 800));

    // Mount a Mock terminal shown and focused on out_a.
    let sid = app.alloc_surface_id();
    let target = app.terms.local.clone();
    let mock_term = TerminalProvider::mock_for_stage_test(
        sid,
        target,
        "mock-term".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    let (win_id, _) = app
        .register_provider_window_split(
            HostProvider::Terminal(Box::new(mock_term)),
            Some(ws_a),
            SplitPlacement::Default,
            true,
        )
        .expect("register mock terminal");
    app.wm.dispatch(WmAction::FocusWindow(win_id));
    app.drain_wm_effects();
    assert_eq!(app.wm.seat.keyboard_focus, Some(win_id));
    assert!(app.wm.window_shown(win_id));

    // Push a screen with selectable text on row 0 and settle completely.
    let mut initial_scr = Screen::new(80, 24);
    initial_scr.generation = 2;
    for (col, ch) in "hello world".chars().enumerate() {
        initial_scr.row_mut(0)[col].content = u32::from(ch);
    }
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        t.push_mock_screen_for_test(initial_scr);
    }
    let t0 = Instant::now();
    let _ = app.tick_frame(t0);
    let _ = app.tick_frame(t0 + Duration::from_millis(1));
    app.screens.clear_redraw(out_a);
    app.screens.clear_redraw(out_b);
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        let _ = t.take_mock_sent_for_test();
    }
    assert!(!app.screens.needs_redraw(out_a));
    assert!(!app.screens.needs_redraw(out_b));

    // 1. Key press then release into settled Mock terminal: redraw_requests(out_a) unchanged
    //    AND Mock `sent` holds 2 Keys (non-vacuous!).
    let req_a0 = app.screens.redraw_requests(out_a);
    let req_b0 = app.screens.redraw_requests(out_b);
    let press_a = SurfaceInput::Key {
        key: "a".into(),
        code: Some("KeyA".into()),
        text: Some("a".into()),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    };
    let release_a = SurfaceInput::Key {
        key: "a".into(),
        code: Some("KeyA".into()),
        text: None,
        pressed: false,
        repeat: false,
        mods: Modifiers::default(),
    };
    assert!(!app.route_focused_key_input(out_a, press_a));
    assert!(!app.route_focused_key_input(out_a, release_a));
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_a0,
        "key press+release without local mutation must NOT schedule redraw"
    );
    assert!(!app.screens.needs_redraw(out_a));
    let sent_keys = match app.providers.get_mut(&sid) {
        Some(HostProvider::Terminal(t)) => t.take_mock_sent_for_test(),
        _ => panic!("missing mock terminal"),
    };
    assert_eq!(
        sent_keys.len(),
        2,
        "Mock sent must hold 2 Keys (non-vacuous), got {sent_keys:?}"
    );
    assert!(matches!(sent_keys[0], MockSent::Key(_)));
    assert!(matches!(sent_keys[1], MockSent::Key(_)));

    // 2. IME paste text without selection: redraw_requests(out_a) unchanged AND Mock `sent`
    //    holds the Paste.
    assert!(!app.route_ime_text(out_a, "nihao".into()));
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_a0,
        "IME paste without selection must NOT schedule redraw"
    );
    assert!(!app.screens.needs_redraw(out_a));
    let sent_paste = match app.providers.get_mut(&sid) {
        Some(HostProvider::Terminal(t)) => t.take_mock_sent_for_test(),
        _ => panic!("missing mock terminal"),
    };
    assert_eq!(sent_paste, vec![MockSent::Paste("nihao".into())]);

    // 3. Active selection + selection_clear_on_typing: key press DOES clear selection and
    //    increments redraw_requests(out_a) by 1 — routing to out_a (focused surface's output)
    //    even when the key event arrived on out_b!
    assert!(app.live_config.terminal.selection_clear_on_typing);
    let sel_changed = app.route_surface_events(vec![
        (
            sid,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 1.0,
                y: 4.0,
                mods: Modifiers::default(),
            },
        ),
        (
            sid,
            SurfaceInput::PointerMotion {
                x: 46.0,
                y: 4.0,
                mods: Modifiers::default(),
            },
        ),
        (
            sid,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 46.0,
                y: 4.0,
                mods: Modifiers::default(),
            },
        ),
    ]);
    assert!(sel_changed, "drag selection must mark out_a dirty");
    app.screens.clear_redraw(out_a);
    let req_a_sel = app.screens.redraw_requests(out_a);
    let req_b_sel = app.screens.redraw_requests(out_b);
    assert_eq!(req_b_sel, req_b0);
    let has_sel_before = match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.has_selection(),
        _ => false,
    };
    assert!(has_sel_before);

    // Send key press arriving on out_b while focused terminal lives on out_a.
    let press_b = SurfaceInput::Key {
        key: "b".into(),
        code: Some("KeyB".into()),
        text: Some("b".into()),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    };
    assert!(
        app.route_focused_key_input(out_b, press_b),
        "clearing selection on typing must return true"
    );
    let has_sel_after = match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.has_selection(),
        _ => false,
    };
    assert!(!has_sel_after, "key press must clear active selection");
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_a_sel + 1,
        "selection clear must mark focused surface's output (out_a) dirty by 1"
    );
    assert_eq!(
        app.screens.redraw_requests(out_b),
        req_b_sel,
        "event-receiving out_b must NOT be marked dirty for out_a's terminal"
    );
    app.screens.clear_redraw(out_a);

    // 4. Pending mock screen commit increments redraw_requests(out_a) by 1 after tick_frame(t).
    let req_a_pre_commit = app.screens.redraw_requests(out_a);
    let mut next_scr = Screen::new(80, 24);
    next_scr.generation = 3;
    next_scr.row_mut(0)[0].content = u32::from('x');
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        t.push_mock_screen_for_test(next_scr);
    }
    let _ = app.tick_frame(t0 + Duration::from_millis(10));
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_a_pre_commit + 1,
        "mock screen commit must increment redraw_requests(out_a) by 1"
    );
    assert!(app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_b), req_b_sel);
}
