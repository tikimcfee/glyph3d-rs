//! Unit tests for single-line paste sanitization, Stage UI text-input clipboard chords,
//! terminal selection copy/OSC 52 isolation, and provider-specific host paste interception.

use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use glyph_wm::{SplitPlacement, WmAction};

use super::clipboard::sanitize_single_line_paste;
use super::route::UiTextChord;
use crate::app::control::tests::{private_dir, test_app};
use crate::clipboard::HostClipboard;
use crate::providers::HostProvider;

#[test]
fn single_line_paste_sanitizes_newlines_and_control_chars() {
    assert_eq!(
        sanitize_single_line_paste("foo\r\nbar\nbaz\tqux\x07!"),
        "foo bar baz qux!"
    );
}

#[test]
fn ui_text_chords_and_terminal_copy_clear_round_trip_through_clipboard() {
    let dir = private_dir("clip-flow");
    let mut app = test_app(&dir.0);
    app.clipboard = Some(HostClipboard::in_memory());
    app.wm.add_output("out-1", (1200.0, 800.0), 1.0);

    let out_id = app.wm.seat.active_output.expect("active output");

    // 1. Open palette, type, copy, cut, paste (twice -> never deduplicated!), and clear.
    app.palette.open();
    let _ = app.palette.handle_text("hello");
    app.handle_ui_text_chord(out_id, UiTextChord::Copy);
    assert_eq!(
        app.clipboard
            .as_ref()
            .unwrap()
            .get_text_in_memory()
            .as_deref(),
        Some("hello")
    );
    assert_eq!(app.palette.query_text(), "hello");

    app.handle_ui_text_chord(out_id, UiTextChord::Cut);
    assert_eq!(app.palette.query_text(), "");
    assert_eq!(
        app.clipboard
            .as_ref()
            .unwrap()
            .get_text_in_memory()
            .as_deref(),
        Some("hello")
    );

    // Paste a multi-line clipboard string into palette twice: both pastes land cleanly.
    app.clipboard
        .as_mut()
        .unwrap()
        .write_from_stage("alpha\nbeta".to_owned());
    app.handle_ui_text_chord(out_id, UiTextChord::Paste);
    assert!(app.drain_clipboard_reads());
    assert_eq!(app.palette.query_text(), "alpha beta");

    app.handle_ui_text_chord(out_id, UiTextChord::Paste);
    assert!(app.drain_clipboard_reads());
    assert_eq!(app.palette.query_text(), "alpha betaalpha beta");

    app.handle_ui_text_chord(out_id, UiTextChord::ClearLine);
    assert_eq!(app.palette.query_text(), "");
    app.palette.close();

    // 2. Open a terminal window, drag-select text on its waiting screen, and verify
    //    `handle_host_copy` writes clipboard AND clears the selection automatically.
    let (win_id, sid) = app
        .open_terminal_window(
            term_session::Target::namespace("test"),
            "t1".into(),
            None,
            "ready",
            SplitPlacement::Default,
            true,
        )
        .expect("open terminal");
    app.wm.dispatch(WmAction::FocusWindow(win_id));
    app.drain_wm_effects();

    // Select "ready" on bottom row (row 31) via drag >= 4px.
    let bottom_y = 31.0 * crate::providers::terminal::DEFAULT_CELL_SIZE.1 + 5.0;
    app.route_surface_events(vec![
        (
            sid,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 1.0,
                y: bottom_y,
                mods: Modifiers::default(),
            },
        ),
        (
            sid,
            SurfaceInput::PointerMotion {
                x: 46.0,
                y: bottom_y,
                mods: Modifiers::default(),
            },
        ),
        (
            sid,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 46.0,
                y: bottom_y,
                mods: Modifiers::default(),
            },
        ),
    ]);
    let has_sel_before = match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.selection_bounds().is_some(),
        _ => false,
    };
    assert!(has_sel_before, "drag must create a terminal selection");

    app.handle_host_copy();
    assert_eq!(
        app.clipboard
            .as_ref()
            .unwrap()
            .get_text_in_memory()
            .as_deref(),
        Some("ready")
    );
    let has_sel_after = match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.selection_bounds().is_some(),
        _ => false,
    };
    assert!(
        !has_sel_after,
        "Copy must automatically clear the terminal selection"
    );

    // 3. OSC 52 clipboard ("c"), primary ("p"), and empty clear ("c", "") route cleanly.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        t.push_clipboard_write_for_test(term_session::ClipboardWrite {
            selection: "c".to_owned(),
            text: "osc52-clip".to_owned(),
        });
        t.push_clipboard_write_for_test(term_session::ClipboardWrite {
            selection: "p".to_owned(),
            text: "osc52-prim".to_owned(),
        });
    }
    let _ = app.drain_terminal_side_effects();
    assert_eq!(
        app.clipboard
            .as_ref()
            .unwrap()
            .get_text_in_memory()
            .as_deref(),
        Some("osc52-clip")
    );
    assert_eq!(
        app.clipboard
            .as_ref()
            .unwrap()
            .get_primary_in_memory()
            .as_deref(),
        Some("osc52-prim")
    );
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        t.push_clipboard_write_for_test(term_session::ClipboardWrite {
            selection: "c".to_owned(),
            text: String::new(),
        });
    }
    let _ = app.drain_terminal_side_effects();
    assert_eq!(app.clipboard.as_ref().unwrap().get_text_in_memory(), None);
    assert_eq!(
        app.clipboard
            .as_ref()
            .unwrap()
            .get_primary_in_memory()
            .as_deref(),
        Some("osc52-prim")
    );

    // 4. Unfocused background terminal OSC 52 writes are drained & discarded (never clobber
    //    the clipboard now or when later focused).
    let (bg_win, bg_sid) = app
        .open_terminal_window(
            term_session::Target::namespace("test"),
            "t2-bg".into(),
            None,
            "bg",
            SplitPlacement::Default,
            false,
        )
        .expect("open background terminal");
    app.wm.dispatch(WmAction::FocusWindow(win_id));
    app.drain_wm_effects();
    app.clipboard
        .as_mut()
        .unwrap()
        .write_from_stage("keep-me".to_owned());
    if let Some(HostProvider::Terminal(bg)) = app.providers.get_mut(&bg_sid) {
        bg.push_clipboard_write_for_test(term_session::ClipboardWrite {
            selection: "c".to_owned(),
            text: "clobbered-by-bg".to_owned(),
        });
    }
    let _ = app.drain_terminal_side_effects();
    assert_eq!(
        app.clipboard
            .as_ref()
            .unwrap()
            .get_text_in_memory()
            .as_deref(),
        Some("keep-me")
    );
    // Focusing the background terminal later must NOT replay the dropped write.
    app.wm.dispatch(WmAction::FocusWindow(bg_win));
    app.drain_wm_effects();
    let _ = app.drain_terminal_side_effects();
    assert_eq!(
        app.clipboard
            .as_ref()
            .unwrap()
            .get_text_in_memory()
            .as_deref(),
        Some("keep-me")
    );
}

#[test]
fn host_paste_intercepts_terminal_ring_and_remote_stream_but_preserves_media_and_wayland() {
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Instant;

    use glyph_port::{SurfaceMeta, SurfacePortResponse};
    use glyph_wayland::{ClientId, SurfaceKey};
    use glyph_wm::SurfaceId;
    use term_session::Role;

    use crate::input::HostKeyCommand;
    use crate::providers::terminal::{TerminalProvider, DEFAULT_CELL_SIZE};

    let dir = private_dir("host-paste-providers");
    let mut app = test_app(&dir.0);
    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a = app.wm.outputs[&out_a].active_workspace;

    // 0. Terminal: both Copy and Paste are intercepted.
    let term_sid = app.alloc_surface_id();
    let term_target = app.terms.local.clone();
    let term = TerminalProvider::mock_for_stage_test(
        term_sid,
        term_target,
        "paste-term".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    let (term_win, _) = app
        .register_provider_window_split(
            HostProvider::Terminal(Box::new(term)),
            Some(ws_a),
            SplitPlacement::Default,
            true,
        )
        .expect("register Terminal");
    app.wm.dispatch(WmAction::FocusWindow(term_win));
    assert!(app.should_intercept_keybind(&HostKeyCommand::Paste, false));
    assert!(app.should_intercept_keybind(&HostKeyCommand::Copy, false));

    // 1. ExternalRing: Paste intercepted and forwarded via SurfacePortResponse::Input(Paste).
    let ring_sid = app.alloc_surface_id();
    let ring_tex = app.alloc_texture_id();
    let ring = crate::providers::ExternalRingProvider::new(
        ring_sid,
        SurfaceId(1),
        ring_tex,
        SurfaceMeta::default(),
    );
    let (ring_win, _) = app
        .register_provider_window_split(
            HostProvider::ExternalRing(Box::new(ring)),
            Some(ws_a),
            SplitPlacement::Default,
            true,
        )
        .expect("register ExternalRing");
    app.wm.dispatch(WmAction::FocusWindow(ring_win));
    assert!(app.should_intercept_keybind(&HostKeyCommand::Paste, false));
    assert!(!app.should_intercept_keybind(&HostKeyCommand::Copy, false));
    app.route_surface_events(vec![(
        ring_sid,
        SurfaceInput::Paste("hello ring".to_owned()),
    )]);
    if let Some(HostProvider::ExternalRing(r)) = app.providers.get_mut(&ring_sid) {
        assert!(r.take_responses().contains(&SurfacePortResponse::Input {
            event: SurfaceInput::Paste("hello ring".to_owned()),
        }));
    }

    // 2. RemoteStream: neither Copy nor Paste is intercepted — host clipboard syncs directly into
    //    the guest's Wayland selection on focus gain / host update via RemotePacket::SetClipboard
    //    so in-app Cmd+V / Ctrl+V preserves rich MIME types just like local nested Wayland.
    let (rs_client, _rs_server) = UnixStream::pair().expect("pair");
    let rs_sid = app.alloc_surface_id();
    let rs_tex = app.alloc_texture_id();
    let rs = crate::providers::RemoteStreamProvider::from_unix_stream(
        rs_sid,
        rs_tex,
        rs_client,
        "unix:paste".to_owned(),
        Some("paste".to_owned()),
        Arc::new(|| {}),
    )
    .expect("remote stream");
    let (rs_win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteStream(Box::new(rs)),
            Some(ws_a),
            SplitPlacement::Default,
            true,
        )
        .expect("register RemoteStream");
    app.wm.dispatch(WmAction::FocusWindow(rs_win));
    assert!(!app.should_intercept_keybind(&HostKeyCommand::Paste, false));
    assert!(!app.should_intercept_keybind(&HostKeyCommand::Copy, false));

    // 3. RemoteMedia (glyph-desk): Paste MUST NOT be intercepted because EIS currently
    //    discards wire `SurfaceInput::Paste`; letting chords pass as key events preserves
    //    remote desktop clipboard paste.
    let (ctrl_c, _ctrl_s) = UnixStream::pair().expect("ctrl pair");
    let (data_c, _data_s) = UnixStream::pair().expect("data pair");
    let media_sid = app.alloc_surface_id();
    let media_tex = app.alloc_texture_id();
    let media = crate::media::RemoteMediaProvider::from_split_streams(
        media_sid,
        media_tex,
        ctrl_c,
        data_c,
        Box::new(glyph_media::RawBgraCodec::new()),
        "media:peer/stage.desk.v1".to_owned(),
        Some("desk".to_owned()),
        Arc::new(|| {}),
    )
    .expect("remote media");
    let (media_win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(media)),
            Some(ws_a),
            SplitPlacement::Default,
            true,
        )
        .expect("register RemoteMedia");
    app.wm.dispatch(WmAction::FocusWindow(media_win));
    assert!(
        !app.should_intercept_keybind(&HostKeyCommand::Paste, false),
        "RemoteMedia surfaces must pass paste chords as key events until glyph-desk handles Paste"
    );
    assert!(!app.should_intercept_keybind(&HostKeyCommand::Copy, false));

    // 4. Wayland: Paste MUST NOT be intercepted (preserves wl_data_device shortcuts).
    let wl_sid = app.alloc_surface_id();
    let wl_tex = app.alloc_texture_id();
    let wl = crate::providers::WaylandSurfaceProvider::new(
        wl_sid,
        SurfaceKey {
            client: ClientId(7),
            object_id: 3,
        },
        wl_tex,
        "app".to_owned(),
        "org.example.App".to_owned(),
        Instant::now(),
    );
    let (wl_win, _) = app
        .register_provider_window_split(
            HostProvider::Wayland(Box::new(wl)),
            Some(ws_a),
            SplitPlacement::Default,
            true,
        )
        .expect("register Wayland");
    app.wm.dispatch(WmAction::FocusWindow(wl_win));
    assert!(
        !app.should_intercept_keybind(&HostKeyCommand::Paste, false),
        "nested Wayland surfaces must keep their own wl_data_device Paste shortcut"
    );
    assert!(!app.should_intercept_keybind(&HostKeyCommand::Copy, false));
}
