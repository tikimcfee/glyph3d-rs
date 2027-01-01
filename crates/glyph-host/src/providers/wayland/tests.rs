use std::collections::BTreeMap;

use glyph_port::Modifiers;
use glyph_wm::{ConfigureSerial, WindowStateFlags};

use super::*;

/// Environment every nested Wayland child gets, so toolkits pick the nested display.
pub(crate) fn wayland_child_env(wayland_display: &str) -> BTreeMap<String, String> {
    wayland_child_env_with_runtime(wayland_display, None)
}

/// Like [`wayland_child_env`], also exporting `XDG_RUNTIME_DIR` when `runtime_dir` is known.
pub(crate) fn wayland_child_env_with_runtime(
    wayland_display: &str,
    runtime_dir: Option<&Path>,
) -> BTreeMap<String, String> {
    crate::providers::terminal::nested_wayland_terminal_env(wayland_display, runtime_dir)
        .into_iter()
        .filter_map(|(k, v)| v.map(|val| (k, val)))
        .collect()
}

impl WaylandManager {
    /// Start the nested server unless `requested_display` is `Some("none")`, `wl_shm` only.
    /// Never fails: an unavailable server is logged and the manager stays disabled.
    pub(crate) fn start(
        requested_display: Option<&str>,
        output_size: (u32, u32),
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::start_with_dmabuf(requested_display, output_size, None, wake)
    }

    pub(crate) fn surface_count(&self) -> usize {
        self.surfaces.len()
    }
}

fn key(object_id: u32) -> SurfaceKey {
    SurfaceKey {
        client: ClientId(1),
        object_id,
    }
}

fn provider() -> WaylandSurfaceProvider {
    WaylandSurfaceProvider::new(
        SurfaceId(40),
        key(3),
        900,
        "Kate".to_owned(),
        "org.kde.kate".to_owned(),
        Instant::now(),
    )
}

fn key_input(key: &str, code: Option<&str>, pressed: bool) -> CompositorMessage {
    CompositorMessage::Input {
        surface: SurfaceId(40),
        event: SurfaceInput::Key {
            key: key.to_owned(),
            code: code.map(str::to_owned),
            text: None,
            pressed,
            repeat: false,
            mods: Modifiers::default(),
        },
    }
}

#[test]
fn w3c_code_table_covers_letters_digits_named_and_modifiers() {
    let letters = "QWERTYUIOP";
    for (i, c) in letters.chars().enumerate() {
        assert_eq!(w3c_code_to_evdev(&format!("Key{c}")), Some(16 + i as u32));
    }
    let home = "ASDFGHJKL";
    for (i, c) in home.chars().enumerate() {
        assert_eq!(w3c_code_to_evdev(&format!("Key{c}")), Some(30 + i as u32));
    }
    let bottom = "ZXCVBNM";
    for (i, c) in bottom.chars().enumerate() {
        assert_eq!(w3c_code_to_evdev(&format!("Key{c}")), Some(44 + i as u32));
    }
    for d in 1..=9u32 {
        assert_eq!(w3c_code_to_evdev(&format!("Digit{d}")), Some(1 + d));
    }
    assert_eq!(w3c_code_to_evdev("Digit0"), Some(11));
    for f in 1..=10u32 {
        assert_eq!(w3c_code_to_evdev(&format!("F{f}")), Some(58 + f));
    }
    assert_eq!(w3c_code_to_evdev("F11"), Some(87));
    assert_eq!(w3c_code_to_evdev("F12"), Some(88));
    let named = [
        ("Escape", 1),
        ("Backspace", 14),
        ("Tab", 15),
        ("Enter", 28),
        ("Space", 57),
        ("ArrowUp", 103),
        ("ArrowLeft", 105),
        ("ArrowRight", 106),
        ("ArrowDown", 108),
        ("Minus", 12),
        ("Equal", 13),
        ("BracketLeft", 26),
        ("BracketRight", 27),
        ("Semicolon", 39),
        ("Quote", 40),
        ("Backquote", 41),
        ("Backslash", 43),
        ("Comma", 51),
        ("Period", 52),
        ("Slash", 53),
        ("ShiftLeft", 42),
        ("ShiftRight", 54),
        ("ControlLeft", 29),
        ("ControlRight", 97),
        ("AltLeft", 56),
        ("AltRight", 100),
        ("MetaLeft", 125),
        ("SuperLeft", 125),
        ("MetaRight", 126),
        ("Delete", 111),
        ("Home", 102),
        ("End", 107),
        ("PageUp", 104),
        ("PageDown", 109),
    ];
    for (code, ev) in named {
        assert_eq!(w3c_code_to_evdev(code), Some(ev), "{code}");
    }
    assert_eq!(w3c_code_to_evdev("KeyÄ"), None);
    assert_eq!(w3c_code_to_evdev(""), None);
}

#[test]
fn mouse_buttons_map_to_linux_btn_codes() {
    assert_eq!(mouse_button_to_linux(MouseButton::Left), Some(0x110));
    assert_eq!(mouse_button_to_linux(MouseButton::Right), Some(0x111));
    assert_eq!(mouse_button_to_linux(MouseButton::Middle), Some(0x112));
    assert_eq!(mouse_button_to_linux(MouseButton::Other(8)), Some(BTN_SIDE));
    assert_eq!(mouse_button_to_linux(MouseButton::Other(42)), None);
}

#[test]
fn shm_frames_convert_to_pixel_frames() {
    let argb = shm_to_pixel_frame(ShmFrame {
        damage: Vec::new(),
        width: 2,
        height: 2,
        stride: 8,
        format: ShmFormat::Argb8888,
        data: vec![1; 16],
        logical_size: None,
        src_crop: None,
        input_region: None,
    })
    .expect("argb");
    assert_eq!(argb.format, PixelFormat::Bgra8);
    assert!(argb.premultiplied);
    let xrgb = shm_to_pixel_frame(ShmFrame {
        damage: Vec::new(),
        width: 2,
        height: 2,
        stride: 12,
        format: ShmFormat::Xrgb8888,
        data: vec![1; 24],
        logical_size: None,
        src_crop: None,
        input_region: None,
    })
    .expect("xrgb");
    assert_eq!(xrgb.format, PixelFormat::Xrgb8);
    assert!(!xrgb.premultiplied);
    assert_eq!(xrgb.stride, 12);
    assert!(shm_to_pixel_frame(ShmFrame {
        damage: Vec::new(),
        width: 2,
        height: 2,
        stride: 8,
        format: ShmFormat::Argb8888,
        data: vec![0; 7],
        logical_size: None,
        src_crop: None,
        input_region: None,
    })
    .is_err());
}

#[test]
fn commit_shm_becomes_pending_upload_and_commit() {
    let mut p = provider();
    let first = p.poll(0.0);
    assert!(matches!(first[0], SurfaceMessage::Register { .. }));
    assert!(p.external_texture().is_none());

    p.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(40),
        configure: WindowConfigure {
            serial: ConfigureSerial(2),
            width: 800.0,
            height: 600.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    assert_eq!(p.pixels().expect_px(), (800, 600));

    p.handle_wayland_event(WaylandEvent::CommitShm {
        surface: key(3),
        frame: ShmFrame {
            damage: Vec::new(),
            width: 800,
            height: 600,
            stride: 3200,
            format: ShmFormat::Argb8888,
            data: vec![0x80; 3200 * 600],
            logical_size: None,
            src_crop: None,
            input_region: None,
        },
    });
    let msgs = p.poll(0.0);
    assert!(msgs.iter().any(|m| matches!(
        m,
        SurfaceMessage::Commit {
            ack_configure: Some(ConfigureSerial(2)),
            committed_size: (800.0, 600.0),
            ..
        }
    )));

    let frame = p.take_pixel_frame().expect("frame pending for upload");
    assert_eq!((frame.width, frame.height), (800, 600));
    assert!(p.take_pixel_frame().is_none());
    p.pixels_mut().mark_presented(&frame);
    let desc = p.external_texture().expect("texture after upload");
    assert_eq!(desc.texture_id, 900);
    assert_eq!(desc.expect_px, (800, 600));
}

#[test]
fn configure_focus_input_and_close_translate_to_wayland_commands() {
    let mut p = provider();
    p.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(40),
        configure: WindowConfigure {
            serial: ConfigureSerial(1),
            width: 1023.6,
            height: 700.2,
            depth: 0.0,
            flags: WindowStateFlags {
                resizing: true,
                ..WindowStateFlags::default()
            },
        },
    });
    p.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(40),
        focused: true,
    });
    let cmds = p.take_commands();
    assert!(matches!(
        cmds[0],
        WaylandCommand::ConfigureToplevel {
            width: 1024,
            height: 700,
            activated: false,
            resizing: true,
            ..
        }
    ));
    assert!(matches!(
        cmds[1],
        WaylandCommand::KeyboardFocus { surface: Some(k) } if k == key(3)
    ));
    assert!(matches!(
        cmds[2],
        WaylandCommand::ConfigureToplevel {
            activated: true,
            ..
        }
    ));

    // Press (with a repeat) and release of KeyA: one press, one release.
    p.handle_message(key_input("a", Some("KeyA"), true));
    p.handle_message(key_input("a", Some("KeyA"), true));
    p.handle_message(key_input("a", Some("KeyA"), false));
    // No physical code: the logical name of a named key still maps.
    p.handle_message(key_input("Enter", None, true));
    let keys: Vec<(u32, bool)> = p
        .take_commands()
        .into_iter()
        .filter_map(|c| match c {
            WaylandCommand::Key {
                evdev_keycode,
                pressed,
                ..
            } => Some((evdev_keycode, pressed)),
            _ => None,
        })
        .collect();
    assert_eq!(keys, vec![(30, true), (30, false), (28, true)]);

    // Pointer: first event enters, later ones move; buttons map to BTN_*; scroll inverts.
    p.handle_message(CompositorMessage::Input {
        surface: SurfaceId(40),
        event: SurfaceInput::PointerButton {
            button: MouseButton::Right,
            pressed: true,
            x: 5.0,
            y: 6.0,
            mods: Modifiers::default(),
        },
    });
    p.handle_message(CompositorMessage::Input {
        surface: SurfaceId(40),
        event: SurfaceInput::Scroll {
            dx: 0.0,
            dy: 1.0,
            x: 5.0,
            y: 6.0,
            mods: Modifiers::default(),
        },
    });
    p.handle_message(CompositorMessage::Input {
        surface: SurfaceId(40),
        event: SurfaceInput::PointerLeave,
    });
    let ptr = p.take_commands();
    assert!(matches!(ptr[0], WaylandCommand::PointerEnter { x, y, .. } if x == 5.0 && y == 6.0));
    assert!(matches!(
        ptr[1],
        WaylandCommand::PointerButton {
            linux_button: 0x111,
            pressed: true,
            ..
        }
    ));
    assert!(matches!(ptr[2], WaylandCommand::PointerMotion { .. }));
    assert!(matches!(
        ptr[3],
        WaylandCommand::PointerWheel { dy_steps, .. } if dy_steps < 0.0
    ));
    assert!(matches!(ptr[4], WaylandCommand::PointerLeave { .. }));

    p.frame_done(16);
    p.handle_message(CompositorMessage::CloseRequested {
        surface: SurfaceId(40),
    });
    let tail = p.take_commands();
    assert!(matches!(
        tail[0],
        WaylandCommand::FrameDone { time_ms: 16, .. }
    ));
    assert!(tail
        .iter()
        .any(|c| matches!(c, WaylandCommand::KeyboardLeave { .. })));
    assert!(matches!(
        tail.last(),
        Some(WaylandCommand::CloseToplevel { .. })
    ));
    // Closed: nothing more is queued.
    p.frame_done(32);
    p.handle_message(key_input("a", Some("KeyA"), true));
    assert!(p.take_commands().is_empty());
}

#[test]
fn manager_routes_new_surface_events_and_client_disconnects() {
    let mut m = WaylandManager::disabled();
    assert!(!m.is_active());
    assert!(m.display().is_none());
    assert!(m.drain_events().is_empty());

    let route = m.route(WaylandEvent::ToplevelNew {
        surface: key(3),
        title: "t".to_owned(),
        app_id: "a".to_owned(),
    });
    assert!(matches!(route, WaylandRoute::New { key: k, .. } if k == key(3)));
    m.bind(key(3), SurfaceId(40));
    m.bind(key(4), SurfaceId(41));
    assert!(matches!(
        m.route(WaylandEvent::Mapped { surface: key(3) }),
        WaylandRoute::Surface(SurfaceId(40), _)
    ));
    assert!(matches!(
        m.route(WaylandEvent::Mapped { surface: key(99) }),
        WaylandRoute::Ignore
    ));
    match m.route(WaylandEvent::ClientConnected {
        client: ClientId(7),
        pid: Some(4242),
    }) {
        WaylandRoute::ClientConnected { client, pid } => {
            assert_eq!(client, ClientId(7));
            assert_eq!(pid, Some(4242));
        }
        other => panic!("expected ClientConnected, got {other:?}"),
    }
    match m.route(WaylandEvent::ClientError {
        client: ClientId(7),
        pid: Some(4242),
        reason: "protocol error 0".to_owned(),
    }) {
        WaylandRoute::ClientError {
            client,
            pid,
            reason,
        } => {
            assert_eq!(client, ClientId(7));
            assert_eq!(pid, Some(4242));
            assert_eq!(reason, "protocol error 0");
        }
        other => panic!("expected ClientError, got {other:?}"),
    }
    match m.route(WaylandEvent::ClientDisconnected {
        client: ClientId(1),
    }) {
        WaylandRoute::Closed(sids) => assert_eq!(sids, vec![SurfaceId(40), SurfaceId(41)]),
        other => panic!("expected Closed, got {other:?}"),
    }
    assert_eq!(m.surface_count(), 0);
}

#[test]
fn start_with_none_stays_disabled() {
    let m = WaylandManager::start(Some("none"), (800, 600), Arc::new(|| {}));
    assert!(!m.is_active());
}

#[test]
fn child_env_sets_wayland_toolkit_vars() {
    let env = wayland_child_env("glyph-stage-7");
    assert_eq!(env["WAYLAND_DISPLAY"], "glyph-stage-7");
    assert_eq!(env["QT_QPA_PLATFORM"], "wayland");
    assert_eq!(env["GDK_BACKEND"], "wayland");
    assert_eq!(env["MOZ_ENABLE_WAYLAND"], "1");
    assert_eq!(env["SDL_VIDEODRIVER"], "wayland");
    assert_eq!(env["WINIT_UNIX_BACKEND"], "wayland");
    assert_eq!(env["XDG_SESSION_TYPE"], "wayland");
    assert_eq!(env["NIXOS_OZONE_WL"], "1");
    assert_eq!(env["ELECTRON_OZONE_PLATFORM_HINT"], "wayland");
}

#[test]
fn window_geometry_crops_csd_margins_and_offsets_pointer_coordinates() {
    let mut p = provider();
    p.handle_wayland_event(WaylandEvent::WindowGeometry {
        surface: key(3),
        x: 1,
        y: 1,
        width: 2,
        height: 2,
    });
    // 4x4 buffer where inner 2x2 rect at (1,1) has distinct pixels [9,8,7,255].
    let mut data = vec![0u8; 4 * 4 * 4];
    for y in 1..3 {
        for x in 1..3 {
            let i = (y * 4 + x) * 4;
            data[i..i + 4].copy_from_slice(&[9, 8, 7, 255]);
        }
    }
    p.handle_wayland_event(WaylandEvent::CommitShm {
        surface: key(3),
        frame: ShmFrame {
            damage: Vec::new(),
            width: 4,
            height: 4,
            stride: 16,
            format: ShmFormat::Argb8888,
            data,
            logical_size: None,
            src_crop: None,
            input_region: None,
        },
    });
    let frame = p.take_pixel_frame().expect("cropped frame");
    assert_eq!((frame.width, frame.height, frame.stride), (2, 2, 8));
    assert_eq!(frame.data, [9, 8, 7, 255].repeat(4));

    // Pointer at (5, 6) inside the logical window maps to (6, 7) in buffer space.
    p.handle_message(CompositorMessage::Input {
        surface: SurfaceId(40),
        event: SurfaceInput::PointerMotion {
            x: 5.0,
            y: 6.0,
            mods: Modifiers::default(),
        },
    });
    let cmds = p.take_commands();
    assert!(
        matches!(cmds[0], WaylandCommand::PointerEnter { x, y, .. } if x == 6.0 && y == 7.0),
        "expected pointer offset by geometry origin (1,1), got {cmds:?}"
    );
}

#[test]
fn focus_loss_releases_held_keys_and_sends_surface_scoped_keyboard_leave() {
    let mut p = provider();
    p.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(40),
        focused: true,
    });
    p.handle_message(key_input("Control", Some("ControlLeft"), true));
    p.handle_message(key_input("Alt", Some("AltLeft"), true));
    let _ = p.take_commands();

    p.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(40),
        focused: false,
    });
    let cmds = p.take_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::Key {
                evdev_keycode: 29,
                pressed: false,
                ..
            }
        )),
        "ControlLeft must be released on focus loss: {cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::Key {
                evdev_keycode: 56,
                pressed: false,
                ..
            }
        )),
        "AltLeft must be released on focus loss: {cmds:?}"
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, WaylandCommand::KeyboardLeave { surface } if *surface == key(3))),
        "focus loss must emit surface-scoped KeyboardLeave: {cmds:?}"
    );
}
