//! Unit tests for Wayland output scaling, acquire-hold discrete input classification, and
//! focused key/IME redraw scheduling.

use std::os::unix::net::UnixStream;

use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use glyph_wm::{SplitPlacement, WmAction};

use winit::event::ElementState;
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

use super::{wayland_output_size, window_event_acquire_retry_input, AcquireRetryInput};
use crate::app::control::tests::{private_dir, test_app};
use crate::app::StageApp;
use crate::input::KeyParts;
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

    // 2. IME committed text without selection: redraw_requests(out_a) unchanged AND Mock `sent`
    //    holds raw Input bytes (never wrapped in bracketed-paste escape sequences).
    assert!(!app.route_ime_text(out_a, "nihao".into()));
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_a0,
        "IME commit without selection must NOT schedule redraw"
    );
    assert!(!app.screens.needs_redraw(out_a));
    let sent_ime = match app.providers.get_mut(&sid) {
        Some(HostProvider::Terminal(t)) => t.take_mock_sent_for_test(),
        _ => panic!("missing mock terminal"),
    };
    assert_eq!(sent_ime, vec![MockSent::Input(b"nihao".to_vec())]);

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

/// A Stage with a streamed desktop focused, and the desktop's ends of the control and data
/// channels (the stream closes when either is dropped).
fn streamed_desktop(dir: &std::path::Path) -> (StageApp, UnixStream, UnixStream) {
    use std::sync::Arc;

    let mut app = test_app(dir);
    let (ctrl, host) = UnixStream::pair().expect("ctrl pair");
    host.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("a missing key fails the test instead of hanging it");
    let (data, host_data) = UnixStream::pair().expect("data pair");
    let sid = app.alloc_surface_id();
    let tex = app.alloc_texture_id();
    let media = crate::media::RemoteMediaProvider::from_split_streams(
        sid,
        tex,
        ctrl,
        data,
        Box::new(glyph_media::RawBgraCodec::new()),
        "media:peer/stage.desk.screen/v1".to_owned(),
        Some("desk".to_owned()),
        Arc::new(|| {}),
    )
    .expect("remote media");
    let (win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(media)),
            None,
            SplitPlacement::Default,
            true,
        )
        .expect("register the stream");
    app.wm.dispatch(WmAction::FocusWindow(win));
    app.drain_wm_effects();
    assert_eq!(app.wm.seat.keyboard_focus, Some(win));
    (app, host, host_data)
}

/// Deliver one key as winit would: its own event, for a key that types nothing.
fn key(app: &mut StageApp, code: KeyCode, pressed: bool) {
    let out = *app.wm.outputs.keys().next().expect("output");
    let named = match code {
        KeyCode::SuperLeft => NamedKey::Super,
        KeyCode::ControlLeft => NamedKey::Control,
        _ => NamedKey::F20,
    };
    app.on_key_parts(
        None,
        out,
        &KeyParts {
            physical_key: PhysicalKey::Code(code),
            logical_key: Key::Named(named),
            text: None,
            state: if pressed {
                ElementState::Pressed
            } else {
                ElementState::Released
            },
            repeat: false,
        },
    );
}

/// The keys the desktop got, up to and with the press of `last`.
fn keys_sent(host: &mut UnixStream, last: &str) -> Vec<String> {
    use crate::media::{read_ctrl_msg, PairedControlMsg};

    let mut got = Vec::new();
    while got.last().map(String::as_str) != Some(last) {
        if let PairedControlMsg::Input {
            event: SurfaceInput::Key { code, pressed, .. },
        } = read_ctrl_msg(host).expect("control message")
        {
            let sign = if pressed { '+' } else { '-' };
            got.push(format!("{sign}{}", code.expect("code")));
        }
    }
    got
}

#[test]
fn a_chord_stage_takes_over_a_streamed_desktop_sends_it_nothing() {
    let dir = private_dir("desk-chord");
    let (mut app, mut host, _data) = streamed_desktop(&dir.0);
    // Cmd+K opens the palette over the stream, and again closes it.
    for open in [true, false] {
        key(&mut app, KeyCode::SuperLeft, true);
        key(&mut app, KeyCode::KeyK, true);
        key(&mut app, KeyCode::KeyK, false);
        key(&mut app, KeyCode::SuperLeft, false);
        assert_eq!(app.palette.is_open(), open);
    }
    key(&mut app, KeyCode::KeyA, true);
    assert_eq!(keys_sent(&mut host, "+KeyA"), ["+KeyA"]);
}

#[test]
fn a_key_held_on_a_streamed_desktop_is_released_there_while_the_palette_is_open() {
    let dir = private_dir("desk-held");
    let (mut app, mut host, _data) = streamed_desktop(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    key(&mut app, KeyCode::ControlLeft, true);
    app.open_palette_with_prefix(out, None);
    key(&mut app, KeyCode::ControlLeft, false);
    app.close_palette();
    key(&mut app, KeyCode::KeyA, true);
    assert_eq!(
        keys_sent(&mut host, "+KeyA"),
        ["+ControlLeft", "-ControlLeft", "+KeyA"]
    );
}

#[test]
fn cmd_held_while_focus_moves_into_a_streamed_desktop_reaches_it_with_the_next_key() {
    let dir = private_dir("desk-entry");
    let (mut app, mut host, _data) = streamed_desktop(&dir.0);
    let desk = app.wm.seat.keyboard_focus.expect("the stream");
    app.wm.seat.set_keyboard_focus(None);
    key(&mut app, KeyCode::SuperLeft, true);
    app.wm.dispatch(WmAction::FocusWindow(desk));
    app.drain_wm_effects();
    key(&mut app, KeyCode::KeyC, true);
    key(&mut app, KeyCode::KeyC, false);
    key(&mut app, KeyCode::SuperLeft, false);
    key(&mut app, KeyCode::KeyA, true);
    assert_eq!(
        keys_sent(&mut host, "+KeyA"),
        ["+MetaLeft", "+KeyC", "-KeyC", "-MetaLeft", "+KeyA"]
    );
}

#[test]
fn cmd_pressed_in_the_palette_and_held_into_a_streamed_desktop_is_released_there() {
    let dir = private_dir("desk-palette-held");
    let (mut app, mut host, _data) = streamed_desktop(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    app.open_palette_with_prefix(out, None);
    key(&mut app, KeyCode::SuperLeft, true);
    key(&mut app, KeyCode::KeyK, true);
    key(&mut app, KeyCode::KeyK, false);
    assert!(!app.palette.is_open());
    key(&mut app, KeyCode::KeyC, true);
    key(&mut app, KeyCode::KeyC, false);
    key(&mut app, KeyCode::SuperLeft, false);
    assert_eq!(
        keys_sent(&mut host, "-MetaLeft"),
        ["+MetaLeft", "+KeyC", "-KeyC", "-MetaLeft"]
    );
}

#[test]
fn a_key_still_held_when_the_palette_opens_types_again_after_it_closes() {
    let dir = private_dir("desk-repeat");
    let (mut app, mut host, _data) = streamed_desktop(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    key(&mut app, KeyCode::KeyA, true);
    app.open_palette_with_prefix(out, None);
    // The palette takes the held key's repeat; the release is still the desktop's.
    key(&mut app, KeyCode::KeyA, true);
    key(&mut app, KeyCode::KeyA, false);
    app.close_palette();
    assert!(app.swallowed_keys.is_empty());
    key(&mut app, KeyCode::KeyA, true);
    assert_eq!(keys_sent(&mut host, "-KeyA"), ["+KeyA", "-KeyA"]);
    assert_eq!(keys_sent(&mut host, "+KeyA"), ["+KeyA"]);
}

/// Deliver one key with explicit repeat flag on `out`.
fn key_on(app: &mut StageApp, out: glyph_wm::OutputId, code: KeyCode, pressed: bool, repeat: bool) {
    let logical_key = match code {
        KeyCode::SuperLeft => Key::Named(NamedKey::Super),
        KeyCode::ControlLeft => Key::Named(NamedKey::Control),
        KeyCode::AltLeft => Key::Named(NamedKey::Alt),
        KeyCode::Backspace => Key::Named(NamedKey::Backspace),
        KeyCode::Enter => Key::Named(NamedKey::Enter),
        KeyCode::Escape => Key::Named(NamedKey::Escape),
        KeyCode::KeyA => Key::Character("a".into()),
        KeyCode::KeyF => Key::Character("f".into()),
        KeyCode::KeyH => Key::Character("h".into()),
        KeyCode::KeyK => Key::Character("k".into()),
        KeyCode::KeyQ => Key::Character("q".into()),
        _ => Key::Named(NamedKey::F20),
    };
    app.on_key_parts(
        None,
        out,
        &KeyParts {
            physical_key: PhysicalKey::Code(code),
            logical_key,
            text: None,
            state: if pressed {
                ElementState::Pressed
            } else {
                ElementState::Released
            },
            repeat,
        },
    );
}

/// Press and release the default capture release/toggle chord (`Ctrl+Alt+Super+Backspace`).
fn press_capture_toggle_chord(app: &mut StageApp, out: glyph_wm::OutputId) {
    key_on(app, out, KeyCode::ControlLeft, true, false);
    key_on(app, out, KeyCode::AltLeft, true, false);
    key_on(app, out, KeyCode::SuperLeft, true, false);
    key_on(app, out, KeyCode::Backspace, true, false);
    // Repeat while holding Backspace must stay swallowed and never toggle back.
    key_on(app, out, KeyCode::Backspace, true, true);
    key_on(app, out, KeyCode::Backspace, false, false);
    key_on(app, out, KeyCode::SuperLeft, false, false);
    key_on(app, out, KeyCode::AltLeft, false, false);
    key_on(app, out, KeyCode::ControlLeft, false, false);
}

/// Press and release `Super+<code` (`Cmd+<key>` on macOS, `Super+<key>` on Linux).
fn press_super_chord(app: &mut StageApp, out: glyph_wm::OutputId, code: KeyCode) {
    key_on(app, out, KeyCode::SuperLeft, true, false);
    key_on(app, out, code, true, false);
    key_on(app, out, code, false, false);
    key_on(app, out, KeyCode::SuperLeft, false, false);
}

/// Read control messages from `host` up to and including the first one matching `pred`.
fn read_ctrl_until(
    host: &mut UnixStream,
    mut pred: impl FnMut(&crate::media::PairedControlMsg) -> bool,
) -> Vec<crate::media::PairedControlMsg> {
    let mut got = Vec::new();
    loop {
        let msg = crate::media::read_ctrl_msg(host).expect("control message");
        let done = pred(&msg);
        got.push(msg);
        if done {
            return got;
        }
    }
}

/// Build a focused, camera-backed `desk://` StageApp ready for input-capture tests.
fn focused_streamed_desktop(
    dir: &std::path::Path,
) -> (
    StageApp,
    glyph_wm::OutputId,
    glyph_wm::WindowId,
    glyph_wm::SurfaceId,
    UnixStream,
    UnixStream,
) {
    let (mut app, host, host_data) = streamed_desktop(dir);
    let out = *app.wm.outputs.keys().next().expect("output");
    let vp = app.wm.outputs[&out].logical_size;
    app.screens.register_test_camera(out, vp);
    app.install_output_hud_layers(out);
    app.live_config.anim.enabled = false;
    app.on_focus_gained(out);
    let win = app.wm.seat.keyboard_focus.expect("focused desk window");
    let sid = app.wm.windows[&win].surface;
    (app, out, win, sid, host, host_data)
}

#[test]
fn capture_passthrough_and_release_chord_on_streamed_desktop() {
    use crate::media::PairedControlMsg;
    use glyph_wm::WindowSpec;

    let dir = private_dir("capture-passthrough");
    let (mut app, out, desk, _sid, mut host, _data) = focused_streamed_desktop(&dir.0);

    // Enter capture via Ctrl+Alt+Super+Backspace.
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.input_capture, Some(desk));
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert_eq!(app.screens.test_ime_allowed.get(&out), Some(&false));
    assert!(app.capture_banner_visible);

    // While captured, Cmd+K, Cmd+Enter, Cmd+Q, Cmd+H, and Escape all go to the stream
    // (never opening outer palette or fullscreening outer Stage; macOS QuitStage/HideStage
    // routing is verified directly via `route_key_for_os(.., true)` in `route/tests.rs`).
    press_super_chord(&mut app, out, KeyCode::KeyK);
    press_super_chord(&mut app, out, KeyCode::Enter);
    press_super_chord(&mut app, out, KeyCode::KeyQ);
    press_super_chord(&mut app, out, KeyCode::KeyH);
    key_on(&mut app, out, KeyCode::Escape, true, false);
    key_on(&mut app, out, KeyCode::Escape, false, false);
    assert!(
        !app.palette.is_open(),
        "Cmd+K must pass through while captured"
    );
    assert_eq!(
        app.fullscreen_window_on_output(out),
        None,
        "Cmd+Enter must pass through while captured"
    );

    let forwarded = keys_sent(&mut host, "-Escape");
    for expected in ["+KeyK", "+Enter", "+KeyQ", "+KeyH", "+Escape", "-Escape"] {
        assert!(
            forwarded.iter().any(|k| k == expected),
            "expected {expected} forwarded to stream, got {forwarded:?}"
        );
    }
    assert!(
        !forwarded.iter().any(|k| k.contains("Backspace")),
        "toggle chord Backspace must be swallowed, got {forwarded:?}"
    );

    // Release chord releases capture, sends ReleaseKeys, swallows Backspace, and restores local IME.
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.input_capture, None);
    assert_eq!(app.active_capture_on(out), None);
    assert_eq!(app.screens.test_ime_allowed.get(&out), Some(&true));
    assert!(!app.capture_banner_visible);
    let release_msgs = read_ctrl_until(&mut host, |m| matches!(m, PairedControlMsg::ReleaseKeys));
    assert!(
        !release_msgs.iter().any(|m| matches!(
            m,
            PairedControlMsg::Input {
                event: SurfaceInput::Key {
                    code: Some(c),
                    ..
                }
            } if c == "Backspace"
        )),
        "release chord Backspace must never leak to stream: {release_msgs:?}"
    );

    // After releasing capture, Cmd+K opens outer Stage palette again.
    press_super_chord(&mut app, out, KeyCode::KeyK);
    assert!(app.palette.is_open());
    app.close_palette();

    // Focusing a non-desk window: Ctrl+Alt+Super+Backspace must not enter capture.
    let term_sid = app.alloc_surface_id();
    let term = app
        .wm
        .open_window_split(
            WindowSpec::new(term_sid, "term", "term"),
            SplitPlacement::Default,
        )
        .expect("open terminal");
    app.wm.dispatch(WmAction::FocusWindow(term));
    app.drain_wm_effects();
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.input_capture, None);
}

#[test]
fn capture_pauses_and_resumes_on_blur_and_modal_and_ends_on_focus_change_or_close() {
    use crate::media::PairedControlMsg;
    use glyph_wm::WindowSpec;

    let dir = private_dir("capture-pause-resume");
    let (mut app, out, desk, _sid, mut host, _data) = focused_streamed_desktop(&dir.0);

    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.active_capture_on(out), Some(desk));
    // Dismiss entry banner with a discrete key.
    key_on(&mut app, out, KeyCode::KeyA, true, false);
    key_on(&mut app, out, KeyCode::KeyA, false, false);
    assert!(!app.capture_banner_visible);

    // OS blur pauses capture (keeps intent), sends ReleaseKeys, restores IME.
    app.on_focus_lost(out);
    assert_eq!(app.input_capture, Some(desk));
    assert_eq!(app.active_capture_on(out), None);
    assert_eq!(app.screens.test_ime_allowed.get(&out), Some(&true));
    let _ = read_ctrl_until(&mut host, |m| matches!(m, PairedControlMsg::ReleaseKeys));

    // OS focus return resumes capture automatically, disables IME, and re-shows banner.
    app.on_focus_gained(out);
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert_eq!(app.screens.test_ime_allowed.get(&out), Some(&false));
    assert!(app.capture_banner_visible);

    // Opening a Stage modal pauses capture; closing it resumes capture.
    app.open_palette_with_prefix(out, None);
    assert_eq!(app.input_capture, Some(desk));
    assert_eq!(app.active_capture_on(out), None);
    let _ = read_ctrl_until(&mut host, |m| matches!(m, PairedControlMsg::ReleaseKeys));

    app.close_palette();
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert!(app.capture_banner_visible);

    // Focusing another Stage window ends capture permanently.
    let other_sid = app.alloc_surface_id();
    let other = app
        .wm
        .open_window_split(
            WindowSpec::new(other_sid, "other", "term"),
            SplitPlacement::Default,
        )
        .expect("open sibling");
    app.wm.dispatch(WmAction::FocusWindow(other));
    app.drain_wm_effects();
    assert_eq!(app.input_capture, None);
    assert_eq!(app.active_capture_on(out), None);
    // Focusing back to desk does not resurrect ended capture.
    app.wm.dispatch(WmAction::FocusWindow(desk));
    app.drain_wm_effects();
    assert_eq!(app.input_capture, None);

    // Closing a captured desk window clears capture cleanly.
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.active_capture_on(out), Some(desk));
    app.wm.dispatch(WmAction::CloseFocused);
    app.drain_wm_effects();
    assert_eq!(app.input_capture, None);
    assert_eq!(app.active_capture_on(out), None);
    assert_eq!(app.screens.test_ime_allowed.get(&out), Some(&true));
}

#[test]
fn cmd_enter_takes_stage_and_owned_os_fullscreen_for_every_window_and_auto_captures_desk() {
    use glyph_wm::WindowSpec;

    let dir = private_dir("capture-cmd-enter-fs");
    let (mut app, out_a, desk, _sid, _host, _data) = focused_streamed_desktop(&dir.0);
    let (out_b, _) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_camera(out_b, (1280.0, 800.0));

    // 1. Non-desk window: Cmd+Enter enters Stage + owned OS fullscreen (no capture), and exits both.
    let term_sid = app.alloc_surface_id();
    let term = app
        .wm
        .open_window_split(
            WindowSpec::new(term_sid, "term", "term"),
            SplitPlacement::Default,
        )
        .expect("open terminal");
    app.wm.dispatch(WmAction::FocusWindow(term));
    app.drain_wm_effects();

    press_super_chord(&mut app, out_a, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out_a), Some(term));
    assert!(app.screens.is_os_fullscreen(out_a));
    assert!(!app.screens.is_os_fullscreen(out_b));
    assert_eq!(app.outputs[&out_a].os_fullscreen_owner, Some(term));
    assert_eq!(app.input_capture, None);

    press_super_chord(&mut app, out_a, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out_a), None);
    assert!(!app.screens.is_os_fullscreen(out_a));
    assert_eq!(app.outputs[&out_a].os_fullscreen_owner, None);

    // 2. Manual OS fullscreen (e.g. macOS green button) is NOT exited when leaving Cmd+Enter.
    app.screens.set_os_fullscreen(out_a, true);
    assert_eq!(app.outputs[&out_a].os_fullscreen_owner, None);
    press_super_chord(&mut app, out_a, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out_a), Some(term));
    assert_eq!(app.outputs[&out_a].os_fullscreen_owner, None);
    press_super_chord(&mut app, out_a, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out_a), None);
    assert!(
        app.screens.is_os_fullscreen(out_a),
        "leaving Stage fullscreen must preserve manual OS fullscreen"
    );
    app.screens.set_os_fullscreen(out_a, false);

    // 3. Cmd+F stays windowed full-width (no OS fullscreen, no capture).
    app.wm.dispatch(WmAction::FocusWindow(desk));
    app.drain_wm_effects();
    press_super_chord(&mut app, out_a, KeyCode::KeyF);
    assert_eq!(app.fullscreen_window_on_output(out_a), None);
    assert!(!app.screens.is_os_fullscreen(out_a));
    assert_eq!(app.input_capture, None);

    // 4. desk:// with auto_capture_on_fullscreen = true: Cmd+Enter enters Stage + OS fullscreen + capture.
    app.live_config.desk.auto_capture_on_fullscreen = true;
    press_super_chord(&mut app, out_a, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out_a), Some(desk));
    assert!(app.screens.is_os_fullscreen(out_a));
    assert_eq!(app.active_capture_on(out_a), Some(desk));

    // Releasing capture keeps Stage + OS fullscreen so Cmd+Enter works right away.
    press_capture_toggle_chord(&mut app, out_a);
    assert_eq!(app.input_capture, None);
    assert_eq!(app.fullscreen_window_on_output(out_a), Some(desk));
    assert!(app.screens.is_os_fullscreen(out_a));

    press_super_chord(&mut app, out_a, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out_a), None);
    assert!(!app.screens.is_os_fullscreen(out_a));

    // 5. desk:// with auto_capture_on_fullscreen = false: Cmd+Enter fullscreens without capture.
    app.live_config.desk.auto_capture_on_fullscreen = false;
    press_super_chord(&mut app, out_a, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out_a), Some(desk));
    assert!(app.screens.is_os_fullscreen(out_a));
    assert_eq!(app.input_capture, None);
}

#[test]
fn relative_mouse_locks_on_hidden_cursor_or_toggle_forwards_deltas_and_unlocks_on_every_exit() {
    use crate::media::{PairedControlMsg, RemoteCursorShape};

    let dir = private_dir("capture-relative-mouse");
    let (mut app, out, desk, sid, mut host, _data) = focused_streamed_desktop(&dir.0);

    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert!(!app.is_relative_mouse_locked_on(out));

    // Remote hides cursor (0x0 CursorShape) -> auto-engages OS lock + PointerMode(true).
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(RemoteCursorShape {
            hash: 0,
            width: 0,
            height: 0,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: Vec::new(),
        });
    }
    let _ = app.drain_remote_stream_events();
    assert!(app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&true));
    let _ = read_ctrl_until(&mut host, |m| {
        matches!(m, PairedControlMsg::PointerMode { relative: true })
    });

    // DeviceEvent::MouseMotion streams PointerDelta; CursorMoved is suppressed; neither dismisses banner.
    app.on_cursor_moved(None, out, winit::window::WindowId::dummy(), (250.0, 250.0));
    app.on_device_mouse_motion(14.5, -6.25);
    assert!(
        app.capture_banner_visible,
        "motion must not dismiss the entry banner"
    );
    let delta_msgs = read_ctrl_until(&mut host, |m| {
        matches!(m, PairedControlMsg::PointerDelta { .. })
    });
    assert!(delta_msgs.iter().any(|m| matches!(
        m,
        PairedControlMsg::PointerDelta { dx, dy } if (*dx - 14.5).abs() < 1e-4 && (*dy + 6.25).abs() < 1e-4
    )));
    assert!(
        !delta_msgs.iter().any(|m| matches!(
            m,
            PairedControlMsg::Input {
                event: SurfaceInput::PointerMotion { .. }
            }
        )),
        "absolute CursorMoved must be suppressed while relative lock is active: {delta_msgs:?}"
    );

    // Remote unhides cursor (16x16 CursorShape) -> auto-unlocks + PointerMode(false).
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(RemoteCursorShape {
            hash: 42,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255; 16 * 16 * 4],
        });
    }
    let _ = app.drain_remote_stream_events();
    assert!(!app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&false));
    let _ = read_ctrl_until(&mut host, |m| {
        matches!(m, PairedControlMsg::PointerMode { relative: false })
    });

    // Manual ToggleRelativeMouse engages lock even when remote cursor is visible.
    app.toggle_relative_mouse();
    assert!(app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&true));
    let _ = read_ctrl_until(&mut host, |m| {
        matches!(m, PairedControlMsg::PointerMode { relative: true })
    });

    // Blur unlocks & restores local cursor; focus return re-locks.
    app.on_focus_lost(out);
    assert!(!app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&false));
    let _ = read_ctrl_until(&mut host, |m| {
        matches!(m, PairedControlMsg::PointerMode { relative: false })
    });
    app.on_focus_gained(out);
    assert!(app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&true));
    let _ = read_ctrl_until(&mut host, |m| {
        matches!(m, PairedControlMsg::PointerMode { relative: true })
    });

    // Release chord unlocks & drops manual toggle.
    press_capture_toggle_chord(&mut app, out);
    assert!(!app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&false));
    let _ = read_ctrl_until(&mut host, |m| {
        matches!(m, PairedControlMsg::PointerMode { relative: false })
    });

    // Lock failure cleanly restores unlocked state and resets manual toggle.
    press_capture_toggle_chord(&mut app, out);
    app.screens.test_lock_should_fail = true;
    app.toggle_relative_mouse();
    assert!(!app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&false));
    assert!(!app.manual_relative_mouse);
    app.screens.test_lock_should_fail = false;

    // Exit / Drop safety net always frees & shows the local pointer.
    app.toggle_relative_mouse();
    assert!(app.is_relative_mouse_locked_on(out));
    app.release_capture_on_shutdown();
    assert!(!app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&false));
    assert_eq!(app.input_capture, None);
}

#[test]
fn captured_multi_button_chord_banner_dismissal_and_macos_caps_lock() {
    use crate::media::PairedControlMsg;

    let dir = private_dir("capture-buttons-caps");
    let (mut app, out, desk, _sid, mut host, _data) = focused_streamed_desktop(&dir.0);

    // Compute a point squarely inside the tiled desk window's body.
    let (vp, cam) = app.output_view(out).expect("test output camera");
    let win = &app.wm.windows[&desk];
    let center_world = win.pose.translation
        + glam::Vec3::new(win.bounds.width * 0.5, -win.bounds.height * 0.5, 0.0);
    let ndc = cam.view_proj(vp).project_point3(center_world);
    let body_pt = (
        f64::from((ndc.x * 0.5 + 0.5) * vp.0),
        f64::from((0.5 - ndc.y * 0.5) * vp.1),
    );

    press_capture_toggle_chord(&mut app, out);
    assert!(app.capture_banner_visible);

    // Cursor motion inside body does NOT dismiss the entry banner.
    let dummy_win = winit::window::WindowId::dummy();
    app.on_cursor_moved(None, out, dummy_win, body_pt);
    assert!(
        app.capture_banner_visible,
        "PointerMotion must not dismiss entry banner"
    );

    // Hold Right + Left (ADS + shoot), move pointer far outside tiled bounds, release Left then Right.
    app.on_mouse_button(None, out, dummy_win, true, MouseButton::Right);
    assert!(
        !app.capture_banner_visible,
        "discrete PointerButton press must dismiss entry banner"
    );
    app.on_mouse_button(None, out, dummy_win, true, MouseButton::Left);
    app.on_cursor_moved(None, out, dummy_win, (5.0, 5.0));
    app.on_mouse_button(None, out, dummy_win, false, MouseButton::Left);
    app.on_mouse_button(None, out, dummy_win, false, MouseButton::Right);

    let mut btns = Vec::new();
    let msgs = read_ctrl_until(&mut host, |m| {
        if let PairedControlMsg::Input {
            event: SurfaceInput::PointerButton {
                button, pressed, ..
            },
        } = m
        {
            btns.push((*button, *pressed));
            btns.len() == 4
        } else {
            false
        }
    });
    let _ = msgs;
    assert_eq!(
        btns,
        vec![
            (MouseButton::Right, true),
            (MouseButton::Left, true),
            (MouseButton::Left, false),
            (MouseButton::Right, false),
        ],
        "multi-button chord must deliver every press and release even outside tiled bounds"
    );

    // Re-arm banner via blur+resume; scroll dismisses it and forwards to stream.
    app.on_focus_lost(out);
    app.on_focus_gained(out);
    assert!(app.capture_banner_visible);
    app.on_cursor_moved(None, out, dummy_win, body_pt);
    app.on_wheel(
        out,
        dummy_win,
        winit::event::MouseScrollDelta::LineDelta(0.0, -2.0),
    );
    assert!(
        !app.capture_banner_visible,
        "discrete Scroll must dismiss entry banner"
    );
    let _ = read_ctrl_until(&mut host, |m| {
        matches!(
            m,
            PairedControlMsg::Input {
                event: SurfaceInput::Scroll { .. }
            }
        )
    });

    // macOS local FlagsChanged CapsLock event synthesizes CapsLock press + release to captured stream.
    app.on_macos_caps_lock_toggle(None);
    let caps = keys_sent(&mut host, "-CapsLock");
    assert!(
        caps.windows(2).any(|w| w == ["+CapsLock", "-CapsLock"]),
        "expected synthetic +CapsLock/-CapsLock, got {caps:?}"
    );
}

#[test]
fn capture_visuals_hide_fullscreen_chrome_emit_clickthrough_overlay_and_report_inspect() {
    let dir = private_dir("capture-visuals-inspect");
    let (mut app, out, desk, _sid, _host, _data) = focused_streamed_desktop(&dir.0);
    let hud_ids = app.outputs[&out].hud;
    let vp = app.wm.outputs[&out].logical_size;

    // Tiled capture: dock & minimap stay present, capture_overlay_layer is emitted with 0 hit boxes.
    press_capture_toggle_chord(&mut app, out);
    let built_tiled = app.build_hud_for_output(out);
    assert!(built_tiled.iter().any(|(id, _, _)| *id == hud_ids.dock));
    assert!(built_tiled.iter().any(|(id, _, _)| *id == hud_ids.minimap));
    let (_, _, tiled_overlay) = built_tiled
        .iter()
        .find(|(id, _, _)| *id == app.capture_overlay_layer)
        .expect("capture_overlay_layer must be emitted when captured");
    assert!(tiled_overlay.hit_boxes.is_empty());
    assert!(!tiled_overlay.rects.is_empty());
    assert_eq!(tiled_overlay.texts.len(), 1);
    assert!(!app.is_wm_hud_hit_layer(app.capture_overlay_layer));
    app.store_frame_tables(out, &[], &built_tiled);
    assert!(
        !app.outputs[&out]
            .hit_regions
            .iter()
            .any(|hr| hr.layer_id == app.capture_overlay_layer),
        "capture_overlay_layer must never enter hit_regions"
    );

    let inspect_tiled = app.build_inspect_json(false);
    assert_eq!(inspect_tiled["input_capture_window"].as_u64(), Some(desk.0));
    assert_eq!(inspect_tiled["input_capture_active"].as_bool(), Some(true));
    assert_eq!(
        inspect_tiled["input_capture_relative_mouse"].as_bool(),
        Some(false)
    );

    // Fullscreen capture: outer dock & minimap hide, overlay frames full viewport.
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let built_fs = app.build_hud_for_output(out);
    assert!(
        !built_fs.iter().any(|(id, _, _)| *id == hud_ids.dock),
        "outer dock must hide when fullscreen-captured"
    );
    assert!(
        !built_fs.iter().any(|(id, _, _)| *id == hud_ids.minimap),
        "outer minimap must hide when fullscreen-captured"
    );
    let (_, _, fs_overlay) = built_fs
        .iter()
        .find(|(id, _, _)| *id == app.capture_overlay_layer)
        .expect("capture_overlay_layer must be emitted when fullscreen-captured");
    assert_eq!(fs_overlay.rects[0].rect, [0.0, 0.0, vp.0, vp.1]);
    assert!(fs_overlay.hit_boxes.is_empty());

    // Blur pauses capture: dock & minimap return, overlay disappears, inspect shows paused intent.
    app.on_focus_lost(out);
    let built_paused = app.build_hud_for_output(out);
    assert!(built_paused.iter().any(|(id, _, _)| *id == hud_ids.dock));
    assert!(built_paused.iter().any(|(id, _, _)| *id == hud_ids.minimap));
    assert!(
        !built_paused
            .iter()
            .any(|(id, _, _)| *id == app.capture_overlay_layer),
        "capture_overlay_layer must hide while paused"
    );
    let inspect_paused = app.build_inspect_json(false);
    assert_eq!(
        inspect_paused["input_capture_window"].as_u64(),
        Some(desk.0)
    );
    assert_eq!(
        inspect_paused["input_capture_active"].as_bool(),
        Some(false)
    );
}

#[test]
fn unbound_capture_chord_falls_back_to_default_for_release_and_banner() {
    use crate::keybinds::{KeybindAction, KeybindConfig};
    use crate::media::PairedControlMsg;
    use crate::StageModKey;

    let dir = private_dir("capture-unbound-fallback");
    let (mut app, out, desk, _sid, mut host, _data) = focused_streamed_desktop(&dir.0);

    // Explicitly unbind toggle_input_capture (`overrides.toggle_input_capture = null`).
    let mut cfg = KeybindConfig::default();
    cfg.overrides
        .insert(KeybindAction::ToggleInputCapture, None);
    app.keybinds.set_wm_mod_and_config(StageModKey::Super, cfg);
    assert_eq!(
        app.keybinds
            .primary_chord(KeybindAction::ToggleInputCapture),
        None
    );

    // Uncaptured: unbinding is respected (pressing the default chord does not enter capture).
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.input_capture, None);

    // Enter fullscreen capture via Cmd+Enter.
    press_super_chord(&mut app, out, KeyCode::Enter);
    assert_eq!(app.active_capture_on(out), Some(desk));

    // Banner must show the fallback default chord, never "Unbound".
    let built = app.build_hud_for_output(out);
    let (_, _, overlay) = built
        .iter()
        .find(|(id, _, _)| *id == app.capture_overlay_layer)
        .expect("capture overlay");
    let banner_text = &overlay.texts[0].text;
    assert!(
        !banner_text.contains("Unbound") && banner_text.contains("Backspace"),
        "banner must display fallback release chord, got {banner_text:?}"
    );

    // Built-in default chord must still release capture even while unbound.
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.input_capture, None);
    assert_eq!(app.active_capture_on(out), None);
    let _ = read_ctrl_until(&mut host, |m| matches!(m, PairedControlMsg::ReleaseKeys));
}

#[test]
fn failed_pointer_lock_does_not_retry_until_desired_target_changes() {
    use crate::media::RemoteCursorShape;

    let dir = private_dir("capture-lock-refused-once");
    let (mut app, out, desk, sid, _host, _data) = focused_streamed_desktop(&dir.0);

    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.active_capture_on(out), Some(desk));

    // Remote hides cursor while OS refuses CursorGrabMode::Locked.
    app.screens.test_lock_should_fail = true;
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(RemoteCursorShape {
            hash: 0,
            width: 0,
            height: 0,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: Vec::new(),
        });
    }
    let _ = app.drain_remote_stream_events();
    assert!(!app.is_relative_mouse_locked_on(out));
    assert_eq!(
        app.screens.test_pointer_lock_attempts, 1,
        "initial refusal should attempt once"
    );

    // Repeated cursor moves & syncs while `now_rel` stays unchanged must NOT retry or spam logs.
    let dummy_win = winit::window::WindowId::dummy();
    for i in 0..5 {
        app.on_cursor_moved(None, out, dummy_win, (100.0 + f64::from(i), 100.0));
        app.sync_capture_state();
    }
    assert_eq!(
        app.screens.test_pointer_lock_attempts, 1,
        "refused lock must not retry at mouse rate while desired target is unchanged"
    );

    // Once `now_rel` clears (remote unhides cursor) and re-enters, a later transition retries.
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(RemoteCursorShape {
            hash: 9,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255; 16 * 16 * 4],
        });
    }
    let _ = app.drain_remote_stream_events();
    app.screens.test_lock_should_fail = false;
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(RemoteCursorShape {
            hash: 0,
            width: 0,
            height: 0,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: Vec::new(),
        });
    }
    let _ = app.drain_remote_stream_events();
    assert_eq!(app.screens.test_pointer_lock_attempts, 2);
    assert!(app.is_relative_mouse_locked_on(out));
}

#[test]
fn macos_caps_lock_monitor_resets_stale_state_on_focus_gained() {
    use crate::macos_capture::MACOS_VK_CAPS_LOCK;

    let dir = private_dir("capture-caps-reset");
    let (mut app, out, _desk, _sid, _host, _data) = focused_streamed_desktop(&dir.0);

    // Toggle ON inside Stage, duplicate ON ignored while Stage keeps focus.
    assert!(app
        .macos_caps_monitor
        .observe_flags_changed_for_test(MACOS_VK_CAPS_LOCK, true));
    assert!(!app
        .macos_caps_monitor
        .observe_flags_changed_for_test(MACOS_VK_CAPS_LOCK, true));

    // User switches away, toggles CapsLock OFF in another app (unseen by Stage's local monitor),
    // returns to Stage, and presses CapsLock ON again: focus gain must have cleared stale state.
    app.on_focus_lost(out);
    app.on_focus_gained(out);
    assert!(
        app.macos_caps_monitor
            .observe_flags_changed_for_test(MACOS_VK_CAPS_LOCK, true),
        "focus gain must reset CapsLockTracker so out-of-app toggles never drop the next press"
    );
}

#[test]
fn workspace_switch_preserves_cmd_enter_os_fullscreen_until_owner_leaves_or_closes() {
    use glyph_wm::WindowSpec;

    let dir = private_dir("capture-ws-switch-os-fs");
    let (mut app, out, _desk, _sid, _host, _data) = focused_streamed_desktop(&dir.0);
    let ws1 = app.wm.outputs[&out].active_workspace;
    let ws2 = app.wm.create_workspace(out, "ws2").expect("create ws2");

    let term_sid = app.alloc_surface_id();
    let term = app
        .wm
        .open_window_split(
            WindowSpec::new(term_sid, "term", "term"),
            SplitPlacement::Default,
        )
        .expect("open term");
    app.wm.dispatch(WmAction::FocusWindow(term));
    app.drain_wm_effects();

    // Enter Stage + OS fullscreen on ws1.
    press_super_chord(&mut app, out, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out), Some(term));
    assert!(app.screens.is_os_fullscreen(out));
    assert_eq!(app.outputs[&out].os_fullscreen_owner, Some(term));

    // Switch to ws2: term is still ws1's fullscreen_window, so OS fullscreen stays active.
    app.wm.dispatch(WmAction::SwitchWorkspace(ws2));
    app.drain_wm_effects();
    assert_eq!(app.wm.outputs[&out].active_workspace, ws2);
    assert!(
        app.screens.is_os_fullscreen(out),
        "switching workspaces must NOT drop OS fullscreen while owner stays fullscreen on ws1"
    );
    assert_eq!(app.outputs[&out].os_fullscreen_owner, Some(term));

    // Switch back to ws1: still fullscreen and still owned by term.
    app.wm.dispatch(WmAction::SwitchWorkspace(ws1));
    app.drain_wm_effects();
    assert_eq!(app.fullscreen_window_on_output(out), Some(term));
    assert!(app.screens.is_os_fullscreen(out));

    // Leaving Stage fullscreen on term exits OS fullscreen.
    press_super_chord(&mut app, out, KeyCode::Enter);
    assert_eq!(app.fullscreen_window_on_output(out), None);
    assert!(!app.screens.is_os_fullscreen(out));
    assert_eq!(app.outputs[&out].os_fullscreen_owner, None);

    // Re-enter on ws1, switch to ws2, then close term -> OS fullscreen must exit cleanly.
    press_super_chord(&mut app, out, KeyCode::Enter);
    assert!(app.screens.is_os_fullscreen(out));
    app.wm.dispatch(WmAction::SwitchWorkspace(ws2));
    app.drain_wm_effects();
    assert!(app.screens.is_os_fullscreen(out));
    app.wm.dispatch(WmAction::CloseWindow(term));
    app.drain_wm_effects();
    assert!(
        !app.screens.is_os_fullscreen(out),
        "closing the fullscreen owner must exit owned OS fullscreen"
    );
    assert_eq!(app.outputs[&out].os_fullscreen_owner, None);
}

#[test]
fn stagectl_wm_fullscreen_matches_cmd_enter() {
    use glyph_port::{ControlCommand, ControlRequest};

    let dir = private_dir("capture-stagectl-matches-cmd-enter");
    let (mut app, out, desk, _sid, _host, _data) = focused_streamed_desktop(&dir.0);
    app.live_config.desk.auto_capture_on_fullscreen = true;

    // `stagectl wm fullscreen` enters Stage + owned OS fullscreen + auto-captures desk://,
    // matching Cmd+Enter.
    let (resp, _) = app.handle_control_request(&ControlRequest {
        id: 1,
        command: ControlCommand::Dispatch {
            action: WmAction::ToggleFullscreen,
        },
    });
    assert!(resp.ok);
    app.drain_wm_effects();
    assert_eq!(app.fullscreen_window_on_output(out), Some(desk));
    assert!(app.screens.is_os_fullscreen(out));
    assert_eq!(app.outputs[&out].os_fullscreen_owner, Some(desk));
    assert_eq!(app.active_capture_on(out), Some(desk));

    // Toggling back off exits Stage fullscreen + owned OS fullscreen cleanly.
    let (resp, _) = app.handle_control_request(&ControlRequest {
        id: 2,
        command: ControlCommand::Dispatch {
            action: WmAction::ToggleFullscreen,
        },
    });
    assert!(resp.ok);
    app.drain_wm_effects();
    assert_eq!(app.fullscreen_window_on_output(out), None);
    assert!(!app.screens.is_os_fullscreen(out));
    assert_eq!(app.outputs[&out].os_fullscreen_owner, None);
}

#[test]
fn relative_mouse_warps_to_center_only_when_pointer_is_outside_captured_output() {
    use winit::event::{DeviceId, WindowEvent};

    let dir = private_dir("capture-lock-warp-outside");
    let (mut app, out, desk, _sid, _host, _data) = focused_streamed_desktop(&dir.0);
    let (out_b, _) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_camera(out_b, (1280.0, 800.0));
    let dummy_win = winit::window::WindowId::dummy();

    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.active_capture_on(out), Some(desk));

    // 1. Pointer inside the captured output (`pointer_output == Some(out)`): lock WITHOUT warp.
    app.on_cursor_moved(None, out, dummy_win, (200.0, 200.0));
    assert_eq!(app.pointer_output, Some(out));
    app.toggle_relative_mouse();
    assert_eq!(app.screens.test_pointer_lock_warps, vec![(out, false)]);
    app.toggle_relative_mouse();

    // 2. Pointer leaves the captured output (`CursorLeft` -> `pointer_output == None`): warp first.
    app.handle_window_event_for_output(
        None,
        Some(dummy_win),
        out,
        WindowEvent::CursorLeft {
            device_id: DeviceId::dummy(),
        },
    );
    assert_eq!(app.pointer_output, None);
    app.toggle_relative_mouse();
    assert_eq!(
        app.screens.test_pointer_lock_warps,
        vec![(out, false), (out, true)]
    );
    app.toggle_relative_mouse();

    // 3. Pointer resting on another output (`pointer_output == Some(out_b)`): warp first.
    app.pointer_output = Some(out_b);
    app.toggle_relative_mouse();
    assert_eq!(
        app.screens.test_pointer_lock_warps,
        vec![(out, false), (out, true), (out, true)]
    );
}

#[test]
fn macos_event_tap_permission_prompt_runs_once_on_enable_never_at_startup_or_capture() {
    let dir = private_dir("capture-tap-permission");
    let (mut app, out, desk, _sid, mut host, _data) = focused_streamed_desktop(&dir.0);
    app.test_accessibility_trusted = false;

    let accessibility_notices = |app: &StageApp| {
        app.diagnostics
            .recent_events()
            .iter()
            .filter(|ev| {
                ev.message.contains("System Settings") && ev.message.contains("Accessibility")
            })
            .count()
    };

    // 1. Startup config load (`booted == false`) with `macos_event_tap = true` MUST NOT prompt.
    assert!(!app.booted);
    let mut cfg = app.live_config.clone();
    cfg.desk.macos_event_tap = true;
    app.apply_live_config_inner(cfg, false, false)
        .expect("apply startup config");
    assert_eq!(
        app.test_accessibility_prompts, 0,
        "startup config load must never trigger Accessibility prompt"
    );
    assert_eq!(accessibility_notices(&app), 0);

    // 2. Capture entry with the setting on and no trust MUST NOT prompt macOS, MUST record one
    // ACCESSIBILITY notice for the refusal (not one per event), and still forward normal keys.
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(
        keys_sent(&mut host, "-ControlLeft"),
        ["+ControlLeft", "+AltLeft", "-AltLeft", "-ControlLeft"]
    );
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert_eq!(
        app.test_accessibility_prompts, 0,
        "entering capture must never trigger Accessibility prompt"
    );
    assert_eq!(
        accessibility_notices(&app),
        1,
        "refused capture entry with macos_event_tap enabled must surface an ACCESSIBILITY notice"
    );
    assert!(!app.macos_event_tap.is_running_for_test());
    key_on(&mut app, out, KeyCode::KeyA, true, false);
    key_on(&mut app, out, KeyCode::KeyA, false, false);
    assert_eq!(keys_sent(&mut host, "-KeyA"), ["+KeyA", "-KeyA"]);
    app.sync_capture_state();
    app.sync_capture_state();
    assert_eq!(
        accessibility_notices(&app),
        1,
        "refusal notice must fire once per refusal, not on every subsequent event"
    );

    // 3. After boot, flipping `macos_event_tap` false -> true prompts macOS ONCE and shows notice
    // without duplicating it in the immediately following sync_capture_state().
    app.booted = true;
    let mut off_cfg = app.live_config.clone();
    off_cfg.desk.macos_event_tap = false;
    app.apply_live_config_inner(off_cfg, false, false)
        .expect("disable tap");

    let notices_before_enable = accessibility_notices(&app);
    let mut on_cfg = app.live_config.clone();
    on_cfg.desk.macos_event_tap = true;
    app.apply_live_config_inner(on_cfg.clone(), false, false)
        .expect("enable tap");
    assert_eq!(
        app.test_accessibility_prompts, 1,
        "enabling desk.macos_event_tap after boot must prompt macOS once"
    );
    assert_eq!(
        accessibility_notices(&app),
        notices_before_enable + 1,
        "enabling untrusted tap must record one ACCESSIBILITY notice pointing to System Settings"
    );
    assert!(!app.macos_event_tap.is_running_for_test());

    // Toggling off and back on again must NOT prompt a second time in the same session.
    let mut off2 = app.live_config.clone();
    off2.desk.macos_event_tap = false;
    app.apply_live_config_inner(off2, false, false)
        .expect("disable tap again");
    app.apply_live_config_inner(on_cfg, false, false)
        .expect("re-enable tap");
    assert_eq!(
        app.test_accessibility_prompts, 1,
        "must ask macOS at most once per session"
    );

    // 4. User switches to System Settings (blur), grants Accessibility, and returns -> tap starts.
    app.on_focus_lost(out);
    app.test_accessibility_trusted = true;
    app.on_focus_gained(out);
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert!(
        app.macos_event_tap.is_running_for_test(),
        "tap must start automatically on focus return once Accessibility is granted"
    );
}

#[test]
fn macos_event_tap_exists_only_during_active_capture_and_stops_on_every_exit() {
    let dir = private_dir("capture-tap-lifetime");
    let (mut app, out, desk, _sid, _host, _data) = focused_streamed_desktop(&dir.0);
    app.booted = true;
    app.test_accessibility_trusted = true;

    // Setting off by default: capture does not start the tap.
    assert!(!app.live_config.desk.macos_event_tap);
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert!(!app.macos_event_tap.is_running_for_test());
    assert!(app.macos_event_tap.starts_for_test().is_empty());

    // Turning setting on while captured starts tap immediately with effective release chord.
    let mut cfg = app.live_config.clone();
    cfg.desk.macos_event_tap = true;
    app.apply_live_config_inner(cfg, false, false)
        .expect("enable tap");
    assert!(app.macos_event_tap.is_running_for_test());
    assert_eq!(
        app.macos_event_tap.starts_for_test(),
        &[app.keybinds.effective_capture_release_chord()]
    );
    assert_eq!(app.macos_event_tap.stops_for_test(), 0);

    // Blur pauses capture -> stops tap; focus return resumes -> restarts tap.
    app.on_focus_lost(out);
    assert!(!app.macos_event_tap.is_running_for_test());
    assert_eq!(app.macos_event_tap.stops_for_test(), 1);
    app.on_focus_gained(out);
    assert!(app.macos_event_tap.is_running_for_test());

    // Opening a Stage modal pauses capture -> stops tap; closing restarts tap.
    app.open_palette_with_prefix(out, None);
    assert!(!app.macos_event_tap.is_running_for_test());
    assert_eq!(app.macos_event_tap.stops_for_test(), 2);
    app.close_palette();
    assert!(app.macos_event_tap.is_running_for_test());

    // Release chord ends capture -> stops tap.
    press_capture_toggle_chord(&mut app, out);
    assert!(!app.macos_event_tap.is_running_for_test());
    assert_eq!(app.macos_event_tap.stops_for_test(), 3);

    // Start error stops retries while capture target is unchanged; capture still works.
    app.macos_event_tap.set_should_fail_for_test(true);
    let starts_before = app.macos_event_tap.starts_for_test().len();
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert!(!app.macos_event_tap.is_running_for_test());
    assert_eq!(
        app.macos_event_tap.starts_for_test().len(),
        starts_before + 1
    );
    app.sync_capture_state();
    app.sync_capture_state();
    assert_eq!(
        app.macos_event_tap.starts_for_test().len(),
        starts_before + 1,
        "failed tap start must not retry repeatedly while target is unchanged"
    );
    app.macos_event_tap.set_should_fail_for_test(false);
    press_capture_toggle_chord(&mut app, out);

    // Shutdown / Drop safety net stops active tap.
    press_capture_toggle_chord(&mut app, out);
    assert!(app.macos_event_tap.is_running_for_test());
    app.release_capture_on_shutdown();
    assert!(!app.macos_event_tap.is_running_for_test());
    assert_eq!(app.macos_event_tap.stops_for_test(), 4);

    // Closing the captured desk window stops active tap.
    press_capture_toggle_chord(&mut app, out);
    assert!(app.macos_event_tap.is_running_for_test());
    app.wm.dispatch(WmAction::CloseFocused);
    app.drain_wm_effects();
    assert!(!app.macos_event_tap.is_running_for_test());
    assert_eq!(app.macos_event_tap.stops_for_test(), 5);
}

#[test]
fn macos_event_tap_keys_route_through_on_key_parts_with_remote_modifiers_and_callback_exit() {
    use crate::macos_capture::TapKeyEvent;
    use crate::media::PairedControlMsg;

    let dir = private_dir("capture-tap-routing");
    let (mut app, out, desk, _sid, mut host, _data) = focused_streamed_desktop(&dir.0);
    app.booted = true;
    app.test_accessibility_trusted = true;
    app.live_config.desk.macos_event_tap = true;

    press_capture_toggle_chord(&mut app, out);
    assert_eq!(
        keys_sent(&mut host, "-ControlLeft"),
        ["+ControlLeft", "+AltLeft", "-AltLeft", "-ControlLeft"]
    );
    assert_eq!(app.active_capture_on(out), Some(desk));
    assert!(app.macos_event_tap.is_running_for_test());
    assert!(app.capture_banner_visible);

    let super_mods = glyph_port::Modifiers {
        super_key: true,
        ..Default::default()
    };
    let ctrl_mods = glyph_port::Modifiers {
        ctrl: true,
        ..Default::default()
    };

    // 1. In-order Cmd+Space: Cmd via winit FlagsChanged, Space via tap -> RemoteModifiers flushes
    // MetaLeft + Space cleanly and dismisses the entry banner.
    key_on(&mut app, out, KeyCode::SuperLeft, true, false);
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::Space,
            mods: super_mods,
            pressed: true,
            repeat: false,
        },
    );
    assert!(
        !app.capture_banner_visible,
        "tapped discrete key press must dismiss entry banner via on_key_parts"
    );
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::Space,
            mods: super_mods,
            pressed: false,
            repeat: false,
        },
    );
    key_on(&mut app, out, KeyCode::SuperLeft, false, false);
    assert_eq!(
        keys_sent(&mut host, "-MetaLeft"),
        ["+MetaLeft", "+Space", "-Space", "-MetaLeft"]
    );

    // 2a. Early hitch order: tapped Ctrl+ArrowLeft arrives BEFORE queued ControlLeft FlagsChanged;
    // modifiers apply for that key so +ControlLeft precedes +ArrowLeft, and a plain key afterwards
    // stays plain.
    assert_eq!(app.modifiers.modifiers(), glyph_port::Modifiers::default());
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::ArrowLeft,
            mods: ctrl_mods,
            pressed: true,
            repeat: false,
        },
    );
    assert_eq!(
        app.modifiers.modifiers(),
        glyph_port::Modifiers::default(),
        "tap event must restore ModifierTracker after routing"
    );
    key_on(&mut app, out, KeyCode::ControlLeft, true, false);
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::ArrowLeft,
            mods: ctrl_mods,
            pressed: false,
            repeat: false,
        },
    );
    key_on(&mut app, out, KeyCode::ControlLeft, false, false);
    assert_eq!(
        keys_sent(&mut host, "-ControlLeft"),
        [
            "+ControlLeft",
            "+ArrowLeft",
            "+ControlLeft",
            "-ArrowLeft",
            "-ControlLeft"
        ],
        "tap event arriving before queued Ctrl FlagsChanged must still press ControlLeft first"
    );
    key_on(&mut app, out, KeyCode::KeyA, true, false);
    key_on(&mut app, out, KeyCode::KeyA, false, false);
    assert_eq!(keys_sent(&mut host, "-KeyA"), ["+KeyA", "-KeyA"]);

    // 2b. Late hitch order (winit drains queued NSEvents before user events): ControlLeft down
    // and ControlLeft up run FIRST, THEN tapped ArrowLeft arrives -> remote receives Ctrl+Left,
    // tracker is restored to plain, and the next plain KeyA releases ControlLeft before +KeyA
    // instead of leaking Ctrl+A.
    key_on(&mut app, out, KeyCode::ControlLeft, true, false);
    key_on(&mut app, out, KeyCode::ControlLeft, false, false);
    assert_eq!(
        keys_sent(&mut host, "-ControlLeft"),
        ["+ControlLeft", "-ControlLeft"]
    );
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::ArrowLeft,
            mods: ctrl_mods,
            pressed: true,
            repeat: false,
        },
    );
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::ArrowLeft,
            mods: ctrl_mods,
            pressed: false,
            repeat: false,
        },
    );
    assert_eq!(
        app.modifiers.modifiers(),
        glyph_port::Modifiers::default(),
        "late tapped key must not leave Ctrl stuck in ModifierTracker"
    );
    assert_eq!(
        keys_sent(&mut host, "-ArrowLeft"),
        ["+ControlLeft", "+ArrowLeft", "-ArrowLeft"]
    );
    key_on(&mut app, out, KeyCode::KeyA, true, false);
    key_on(&mut app, out, KeyCode::KeyA, false, false);
    assert_eq!(
        keys_sent(&mut host, "-KeyA"),
        ["-ControlLeft", "+KeyA", "-KeyA"],
        "plain key after late Ctrl+ArrowLeft must release ControlLeft and arrive plain"
    );

    // Same late hitch order for Cmd+Space: SuperLeft down+up drain before tapped Space ->
    // remote gets MetaLeft+Space, tracker stays plain, and following KeyA releases MetaLeft first.
    key_on(&mut app, out, KeyCode::SuperLeft, true, false);
    key_on(&mut app, out, KeyCode::SuperLeft, false, false);
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::Space,
            mods: super_mods,
            pressed: true,
            repeat: false,
        },
    );
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::Space,
            mods: super_mods,
            pressed: false,
            repeat: false,
        },
    );
    assert_eq!(app.modifiers.modifiers(), glyph_port::Modifiers::default());
    assert_eq!(
        keys_sent(&mut host, "-Space"),
        ["+MetaLeft", "+Space", "-Space"]
    );
    key_on(&mut app, out, KeyCode::KeyA, true, false);
    key_on(&mut app, out, KeyCode::KeyA, false, false);
    assert_eq!(
        keys_sent(&mut host, "-KeyA"),
        ["-MetaLeft", "+KeyA", "-KeyA"],
        "plain key after late Cmd+Space must release MetaLeft and arrive plain"
    );

    // 3. Stale queued tap press arriving after blur is dropped (never reaches local Stage,
    // remote stream, or modifier tracker).
    app.on_focus_lost(out);
    let _ = read_ctrl_until(&mut host, |m| matches!(m, PairedControlMsg::ReleaseKeys));
    app.on_macos_tap_key(
        None,
        TapKeyEvent {
            code: KeyCode::Space,
            mods: super_mods,
            pressed: true,
            repeat: false,
        },
    );
    assert_eq!(
        app.modifiers.modifiers(),
        glyph_port::Modifiers::default(),
        "stale dropped tap event after blur must not taint ModifierTracker"
    );
    app.on_focus_gained(out);
    assert!(app.macos_event_tap.is_running_for_test());

    // 4a. Release chord handled in callback (normal order): ends capture, stops tap, sends
    // ReleaseKeys, and swallows trailing Backspace repeat/release from winit.
    app.on_macos_tap_release_capture(KeyCode::Backspace);
    assert_eq!(app.input_capture, None);
    assert!(!app.macos_event_tap.is_running_for_test());
    let _ = read_ctrl_until(&mut host, |m| matches!(m, PairedControlMsg::ReleaseKeys));
    key_on(&mut app, out, KeyCode::Backspace, true, true);
    key_on(&mut app, out, KeyCode::Backspace, false, false);
    key_on(&mut app, out, KeyCode::KeyA, true, false);
    assert_eq!(keys_sent(&mut host, "+KeyA"), ["+KeyA"]);
    key_on(&mut app, out, KeyCode::KeyA, false, false);
    let _ = keys_sent(&mut host, "-KeyA");

    // 4b. Late callback release (winit processed Backspace key-up BEFORE MacosTapReleaseCapture):
    // stale Backspace in swallowed_keys MUST be cleared by the next fresh Backspace press so its
    // auto-repeats are not dropped.
    press_capture_toggle_chord(&mut app, out);
    assert_eq!(
        keys_sent(&mut host, "-ControlLeft"),
        ["+ControlLeft", "+AltLeft", "-AltLeft", "-ControlLeft"]
    );
    key_on(&mut app, out, KeyCode::Backspace, false, false);
    let _ = keys_sent(&mut host, "-Backspace");
    app.on_macos_tap_release_capture(KeyCode::Backspace);
    let _ = read_ctrl_until(&mut host, |m| matches!(m, PairedControlMsg::ReleaseKeys));
    assert!(app.swallowed_keys.contains(&KeyCode::Backspace));
    key_on(&mut app, out, KeyCode::Backspace, true, false);
    key_on(&mut app, out, KeyCode::Backspace, true, true);
    key_on(&mut app, out, KeyCode::Backspace, false, false);
    assert_eq!(
        keys_sent(&mut host, "-Backspace"),
        ["+Backspace", "+Backspace", "-Backspace"],
        "fresh Backspace press must clear stale swallowed_keys so repeats are not dropped"
    );

    // 5. OS tap disable: ends capture, stops tap, unlocks relative mouse, and records notice
    // without falsely blaming Stage slowness.
    press_capture_toggle_chord(&mut app, out);
    app.toggle_relative_mouse();
    assert!(app.macos_event_tap.is_running_for_test());
    assert!(app.is_relative_mouse_locked_on(out));
    app.on_macos_tap_disabled_by_timeout();
    assert_eq!(app.input_capture, None);
    assert!(!app.macos_event_tap.is_running_for_test());
    assert!(!app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&false));
    let _ = read_ctrl_until(&mut host, |m| matches!(m, PairedControlMsg::ReleaseKeys));
    assert!(
        app.diagnostics.recent_events().iter().any(|ev| {
            ev.message.contains("macOS disabled the system-key tap")
                && ev.message.contains("capture ended")
                && !ev.message.contains("slow")
        }),
        "OS tap disable must record an accurate Stage notice saying capture ended"
    );
}

#[test]
fn a_dropped_stream_gives_back_the_keyboard_and_the_pointer_for_its_reconnect_card() {
    use crate::media::RemoteCursorShape;

    let dir = private_dir("capture-dropped-stream");
    let (mut app, out, desk, sid, host, host_data) = focused_streamed_desktop(&dir.0);
    press_capture_toggle_chord(&mut app, out);
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(RemoteCursorShape {
            hash: 0,
            width: 0,
            height: 0,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: Vec::new(),
        });
    }
    let _ = app.drain_remote_stream_events();
    assert!(app.is_relative_mouse_locked_on(out));

    drop((host, host_data));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.is_open_desk_window(desk) {
        assert!(std::time::Instant::now() < deadline, "the drop is noticed");
        std::thread::yield_now();
        let _ = app.drain_remote_stream_events();
    }

    assert!(app.wm.windows.contains_key(&desk), "its card stays open");
    assert_eq!(app.input_capture, None);
    assert!(!app.is_relative_mouse_locked_on(out));
    assert_eq!(app.screens.test_pointer_locked.get(&out), Some(&false));
    // Stage's own keys work again.
    press_super_chord(&mut app, out, KeyCode::KeyK);
    assert!(app.palette.is_open());
}
