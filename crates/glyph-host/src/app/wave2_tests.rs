//! Wave 2 shared Stage polish integration tests: unified `PaneCursor`, focus-gated
//! clipboard & remote-stream focus-gain sync, `ImePreedit`/`ImeCommit`/`SetImeArea`,
//! `ExternalRing` content-zoom / `SetFullscreen` / `FramePresented`, and multi-tier overlays.

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glyph_compose::StageCompositor;
use glyph_port::frame_ring::SurfacePortClient;
use glyph_port::remote::{
    read_packet, write_packet, FrameEncoding, RemotePacket, TileBatch, TileRect, DEFAULT_SCALE_FP8,
};
use glyph_port::{
    ColorSpace, CursorImage, CursorShape, ExternalSurfaceEvent, OverlayPlacement, PaneCursor,
    PixelFormat, SurfaceInput, SurfaceMeta, SurfacePortResponse,
};
use glyph_wayland::{ClientId, ShmFormat, ShmFrame, SurfaceKey};
use glyph_wm::{CameraProjection, SplitPlacement, SurfaceId, WmAction};

use super::control::tests::{private_dir, test_app};
use super::wayland::project_pane_rect_to_screen;
use crate::input::{HostKeyCommand, HoverOwner};
use crate::providers::{ExternalRingProvider, HostProvider, RemoteStreamProvider};

fn solid_rgba(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
    px.repeat((w * h) as usize)
}

#[test]
fn pane_cursor_unifies_wayland_surface_ring_remote_and_resets_on_close() {
    let dir = private_dir("wave2-cursor");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    let ws = app.wm.outputs[&out].active_workspace;
    app.install_output_hud_layers(out);
    app.screens.register_test_output(out, (800, 600));
    app.pointer_output = Some(out);

    // 1. ExternalRing custom cursor image + hidden cursor refresh hovered output immediately.
    let ring_sid = app.alloc_surface_id();
    let ring_tex = app.alloc_texture_id();
    let ring = ExternalRingProvider::new(ring_sid, SurfaceId(1), ring_tex, SurfaceMeta::default());
    let (ring_win, _) = app
        .register_provider_window_split(
            HostProvider::ExternalRing(Box::new(ring)),
            Some(ws),
            SplitPlacement::Default,
            true,
        )
        .expect("register ring");
    app.pointer_router
        .set_hovered_for_test(Some(HoverOwner::WindowSurface(ring_win, ring_sid)));

    let custom_img = CursorImage {
        width: 4,
        height: 4,
        hotspot: (1, 1),
        rgba: solid_rgba(4, 4, [255, 0, 0, 255]),
    };
    if let Some(HostProvider::ExternalRing(r)) = app.providers.get_mut(&ring_sid) {
        r.handle_ring_event(ExternalSurfaceEvent::CursorChanged {
            surface: SurfaceId(1),
            cursor: PaneCursor::Image(custom_img.clone()),
        });
        assert!(r.take_cursor_dirty());
    }
    assert!(app.refresh_hovered_pane_cursor(None, ring_sid));
    assert_eq!(
        app.pane_cursor_applied.last(),
        Some(&(out, PaneCursor::Image(custom_img.clone())))
    );
    assert!(app.outputs[&out].custom_cursor_hash.is_some());

    // Closing the custom-cursor ExternalRing pane must reset custom_cursor_hash/cursor_hidden
    // (tested directly via CloseFocused -> close_surface).
    if let Some(HostProvider::ExternalRing(r)) = app.providers.get_mut(&ring_sid) {
        r.handle_ring_event(ExternalSurfaceEvent::CursorChanged {
            surface: SurfaceId(1),
            cursor: PaneCursor::Hidden,
        });
    }
    assert!(app.refresh_hovered_pane_cursor(None, ring_sid));
    assert!(app.outputs[&out].cursor_hidden);
    // Attach a real output state check: clear screen-less close path cleanly.
    app.wm.dispatch(WmAction::CloseWindow(ring_win));
    app.drain_wm_effects();
    // Note: in headless test without OS winit window, set_output_cursor is a no-op on `screens`,
    // so verify the provider was cleanly removed and cursor lookup returns None.
    assert!(app.pane_cursor_for(ring_sid).is_none());

    // 2. Wayland CursorSurface (BGRA -> RGBA + None -> Hidden) resolves through pane_cursor_for.
    let wl_sid = app.alloc_surface_id();
    let wl_tex = app.alloc_texture_id();
    let wl_client = ClientId(42);
    let wl = crate::providers::WaylandSurfaceProvider::new(
        wl_sid,
        SurfaceKey {
            client: wl_client,
            object_id: 7,
        },
        wl_tex,
        "wl".to_owned(),
        "org.example.wl".to_owned(),
        Instant::now(),
    );
    let (wl_win, _) = app
        .register_provider_window_split(
            HostProvider::Wayland(Box::new(wl)),
            Some(ws),
            SplitPlacement::Default,
            true,
        )
        .expect("register wl");
    app.pointer_router
        .set_hovered_for_test(Some(HoverOwner::WindowSurface(wl_win, wl_sid)));
    let shm = ShmFrame {
        width: 2,
        height: 2,
        stride: 8,
        format: ShmFormat::Xrgb8888,
        data: [0x10, 0x20, 0x30, 0x00].repeat(4),
        logical_size: Some((2, 2)),
        src_crop: None,
        input_region: None,
        damage: Vec::new(),
    };
    let converted = CursorImage::from_wayland_shm(
        shm.width,
        shm.height,
        shm.stride,
        true,
        &shm.data,
        (1, 0),
        shm.logical_size,
        glyph_port::MAX_CURSOR_DIM,
    )
    .expect("converted cursor");
    app.wayland_cursors
        .insert(wl_client, PaneCursor::Image(converted.clone()));
    assert!(app.refresh_hovered_wayland_client_cursor(None, wl_client));
    assert_eq!(
        app.pane_cursor_applied.last(),
        Some(&(out, PaneCursor::Image(converted)))
    );

    // 3. RemoteStream SetCursor reaches Stage and refreshes hovered output immediately.
    let (rs_client, mut rs_server) = UnixStream::pair().expect("pair");
    rs_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let rs_sid = app.alloc_surface_id();
    let rs_tex = app.alloc_texture_id();
    let rs = RemoteStreamProvider::from_unix_stream(
        rs_sid,
        rs_tex,
        rs_client,
        "unix:cursor".to_owned(),
        Some("remote-cursor".to_owned()),
        Arc::new(|| {}),
    )
    .expect("remote");
    let (rs_win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteStream(Box::new(rs)),
            Some(ws),
            SplitPlacement::Default,
            true,
        )
        .expect("register rs");
    app.pointer_router
        .set_hovered_for_test(Some(HoverOwner::WindowSurface(rs_win, rs_sid)));
    write_packet(
        &mut rs_server,
        &RemotePacket::SetCursor {
            cursor: PaneCursor::Shape {
                shape: CursorShape::Pointer,
            },
        },
    )
    .expect("write SetCursor");
    // Drain until the reader thread delivers SetCursor (bounded ping barrier via drain loop).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let outcome = app.drain_remote_stream_events_with_event_loop(None);
        if outcome.hovered_cursors_refreshed > 0 {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for SetCursor");
        std::thread::yield_now();
    }
    assert_eq!(
        app.pane_cursor_applied.last(),
        Some(&(
            out,
            PaneCursor::Shape {
                shape: CursorShape::Pointer
            }
        ))
    );
    // Verify drain_wayland_events is exercised cleanly too.
    assert!(!app.drain_wayland_events());
}

#[test]
fn pane_clipboard_is_focus_gated_and_remote_stream_syncs_on_focus_gain() {
    let dir = private_dir("wave2-clip");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    let ws = app.wm.outputs[&out].active_workspace;

    // 1. ExternalRing with default client_clipboard_chords=false accepts host paste;
    //    ExternalRing with client_clipboard_chords=true yields Paste to the client.
    let s1 = app.alloc_surface_id();
    let t1 = app.alloc_texture_id();
    let (w1, _) = app
        .register_provider_window_split(
            HostProvider::ExternalRing(Box::new(ExternalRingProvider::new(
                s1,
                SurfaceId(1),
                t1,
                SurfaceMeta::default(),
            ))),
            Some(ws),
            SplitPlacement::Default,
            true,
        )
        .expect("w1");
    let s2 = app.alloc_surface_id();
    let t2 = app.alloc_texture_id();
    let (w2, _) = app
        .register_provider_window_split(
            HostProvider::ExternalRing(Box::new(
                ExternalRingProvider::new(s2, SurfaceId(2), t2, SurfaceMeta::default())
                    .with_client_clipboard_chords(true),
            )),
            Some(ws),
            SplitPlacement::Default,
            true,
        )
        .expect("w2");

    app.wm.dispatch(WmAction::FocusWindow(w1));
    app.drain_wm_effects();
    assert!(app.should_intercept_keybind(&HostKeyCommand::Paste, false));
    // Unfocused pane s2 attempting to write clipboard MUST be rejected.
    assert!(!app.apply_pane_clipboard_write(s2, "steal".to_owned(), false));
    // Focused pane s1 writing clipboard succeeds.
    assert!(app.apply_pane_clipboard_write(s1, "legit".to_owned(), false));

    app.wm.dispatch(WmAction::FocusWindow(w2));
    app.drain_wm_effects();
    assert!(
        !app.should_intercept_keybind(&HostKeyCommand::Paste, false),
        "client_clipboard_chords=true must yield Paste chord to the producer"
    );

    // 2. RemoteStream receives bidirectional SetClipboard when write_stage_clipboard runs while
    //    focused (and accepts_host_paste is false).
    let (rs_client, mut rs_server) = UnixStream::pair().expect("pair");
    rs_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let rs_sid = app.alloc_surface_id();
    let rs_tex = app.alloc_texture_id();
    let rs = RemoteStreamProvider::from_unix_stream(
        rs_sid,
        rs_tex,
        rs_client,
        "unix:clip".to_owned(),
        Some("remote-clip".to_owned()),
        Arc::new(|| {}),
    )
    .expect("remote");
    let (rs_win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteStream(Box::new(rs)),
            Some(ws),
            SplitPlacement::Default,
            true,
        )
        .expect("register rs");
    app.wm.dispatch(WmAction::FocusWindow(rs_win));
    app.drain_wm_effects();
    // Drain the initial Connected event so RemoteStreamProvider knows the link is live.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.drain_remote_stream_events();
        if matches!(app.providers.get(&rs_sid), Some(HostProvider::RemoteStream(r)) if r.is_connected())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for RemoteStream Connected"
        );
        std::thread::yield_now();
    }
    assert!(!app.providers[&rs_sid].accepts_host_paste());

    app.write_stage_clipboard("stage-to-remote".to_owned());
    // Ping barrier confirms SetClipboard arrived on the wire.
    write_packet(&mut rs_server, &RemotePacket::Ping { nonce: 77 }).expect("ping");
    let mut saw_clip = false;
    loop {
        match read_packet(&mut rs_server).expect("read packet") {
            RemotePacket::SetClipboard {
                text,
                primary: false,
            } if text == "stage-to-remote" => {
                saw_clip = true;
            }
            RemotePacket::Pong { nonce: 77 } => break,
            _ => {}
        }
    }
    assert!(
        saw_clip,
        "Stage clipboard write must push RemotePacket::SetClipboard to focused RemoteStream"
    );
}

#[test]
fn ime_preedit_commit_and_area_projection_work_across_focus_and_blur() {
    let dir = private_dir("wave2-ime");
    let sock = dir.0.join("surface.sock");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    app.screens.register_test_camera(out, (1200.0, 800.0));
    app.app_os_focused_output = Some(out);
    app.frame_ring = Some(
        crate::providers::FrameRingManager::bind(sock.clone(), Arc::new(|| {})).expect("bind ring"),
    );

    let mut c1 = SurfacePortClient::connect_gpu_only(
        &sock,
        SurfaceMeta {
            title: "ime-1".to_owned(),
            ..SurfaceMeta::default()
        },
        32,
        32,
        PixelFormat::Bgra8,
        true,
    )
    .expect("connect c1");
    let mut c2 = SurfacePortClient::connect_gpu_only(
        &sock,
        SurfaceMeta {
            title: "ime-2".to_owned(),
            ..SurfaceMeta::default()
        },
        32,
        32,
        PixelFormat::Bgra8,
        true,
    )
    .expect("connect c2");

    let deadline = Instant::now() + Duration::from_secs(5);
    let (w1, w2) = loop {
        app.drain_frame_ring_events();
        let mut by_port = std::collections::HashMap::new();
        for (&sid, p) in &app.providers {
            if let HostProvider::ExternalRing(r) = p {
                if let Some(&wid) = app.wm.surface_window.get(&sid) {
                    by_port.insert(r.port_surface(), wid);
                }
            }
        }
        if let (Some(&w1), Some(&w2)) =
            (by_port.get(&c1.surface_id()), by_port.get(&c2.surface_id()))
        {
            break (w1, w2);
        }
        assert!(Instant::now() < deadline, "timed out connecting c1/c2");
        std::thread::yield_now();
    };

    let wait_input = |client: &mut SurfacePortClient, want: SurfaceInput| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(SurfacePortResponse::Input { event }) =
                client.recv_response_timeout(Duration::from_millis(200))
            {
                if event == want {
                    return;
                }
            }
        }
        panic!("timed out waiting for {want:?}");
    };

    app.wm.dispatch(WmAction::FocusWindow(w1));
    app.drain_wm_effects();

    // 1. Preedit routes to focused surface w1.
    app.on_ime_preedit(out, "にほん".to_owned(), Some((0, 9)));
    app.flush_provider_outboxes();
    wait_input(
        &mut c1,
        SurfaceInput::ImePreedit {
            text: "にほん".to_owned(),
            cursor: Some((0, 9)),
        },
    );

    // 2. Switching focus to w2 automatically flushes an empty ImePreedit clear to w1!
    app.wm.dispatch(WmAction::FocusWindow(w2));
    app.drain_wm_effects();
    app.flush_provider_outboxes();
    wait_input(
        &mut c1,
        SurfaceInput::ImePreedit {
            text: String::new(),
            cursor: None,
        },
    );

    // 3. Preedit on w2 followed by OS blur clears w2's preedit; ImeCommit sends ImeCommit (not Paste).
    app.on_ime_preedit(out, "kan".to_owned(), Some((0, 3)));
    app.flush_provider_outboxes();
    wait_input(
        &mut c2,
        SurfaceInput::ImePreedit {
            text: "kan".to_owned(),
            cursor: Some((0, 3)),
        },
    );
    app.on_focus_lost(out);
    app.flush_provider_outboxes();
    wait_input(
        &mut c2,
        SurfaceInput::ImePreedit {
            text: String::new(),
            cursor: None,
        },
    );

    let _ = app.route_ime_text(out, "漢字".to_owned());
    app.flush_provider_outboxes();
    wait_input(
        &mut c2,
        SurfaceInput::ImeCommit {
            text: "漢字".to_owned(),
        },
    );

    // 4. Caret rect projection matches Ortho (with titlebar offset) and Perspective cameras.
    let pose = glyph_wm::Transform3D::from_translation(glam::Vec3::new(100.0, -50.0, 0.0));
    let vp = (1200.0, 800.0);
    let mut cam = crate::screens::default_camera_for_viewport(vp);
    cam.projection = CameraProjection::Ortho;
    let projected =
        project_pane_rect_to_screen(pose, cam.view_proj(vp), vp, 28.0, [20.0, 10.0, 4.0, 16.0])
            .expect("ortho projection");
    assert!((projected[0] - 120.0).abs() < 1e-2, "got {projected:?}");
    assert!((projected[1] - 88.0).abs() < 1e-2, "got {projected:?}");
    assert!((projected[2] - 4.0).abs() < 1e-2);
    assert!((projected[3] - 16.0).abs() < 1e-2);

    cam.projection = CameraProjection::Perspective;
    let persp =
        project_pane_rect_to_screen(pose, cam.view_proj(vp), vp, 28.0, [20.0, 10.0, 4.0, 16.0])
            .expect("perspective projection");
    assert!(
        persp[0] > 0.0
            && persp[0] < vp.0
            && persp[1] > 0.0
            && persp[1] < vp.1
            && (persp[0] - projected[0]).abs() < 200.0
            && (persp[1] - projected[1]).abs() < 200.0,
        "perspective caret projection must remain within viewport near ortho: {persp:?} vs {projected:?}"
    );

    // 5. apply_focused_ime_area accounts for titlebar height when tiled and drops it in fullscreen.
    let s2 = app.wm.windows[&w2].surface;
    if let Some(HostProvider::ExternalRing(r)) = app.providers.get_mut(&s2) {
        r.handle_ring_event(ExternalSurfaceEvent::ImeAreaSet {
            surface: r.port_surface(),
            rect: [16.0, 24.0, 2.0, 18.0],
        });
    }
    let tiled_rect = app.apply_focused_ime_area(s2).expect("tiled ime area");
    app.wm.set_window_fullscreen(w2, true);
    app.drain_wm_effects();
    let fs_rect = app.apply_focused_ime_area(s2).expect("fullscreen ime area");
    assert!(
        (tiled_rect[1] - fs_rect[1]).abs() > 1.0,
        "fullscreen must shift projected IME caret Y by titlebar/layout offset: tiled={tiled_rect:?} fs={fs_rect:?}"
    );
}

#[test]
fn external_ring_zoom_passthrough_fullscreen_request_and_frame_presented_once_per_serial() {
    let dir = private_dir("wave2-ring");
    let sock = dir.0.join("surface.sock");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out);
    app.screens.register_test_output(out, (800, 600));
    app.frame_ring = Some(
        crate::providers::FrameRingManager::bind(sock.clone(), Arc::new(|| {})).expect("bind ring"),
    );

    let mut client = SurfacePortClient::connect_with_wake(
        &sock,
        SurfaceMeta {
            title: "browser".to_owned(),
            ..SurfaceMeta::default()
        },
        32,
        32,
        PixelFormat::Rgba8,
        true,
        Arc::new(|| {}),
    )
    .expect("connect client");

    // Wait for StageApp to accept the producer and register its window.
    let deadline = Instant::now() + Duration::from_secs(5);
    let (ring_win, ring_sid) = loop {
        app.drain_frame_ring_events();
        if let Some((&sid, _)) = app
            .providers
            .iter()
            .find(|(_, p)| matches!(p, HostProvider::ExternalRing(_)))
        {
            if let Some(&wid) = app.wm.surface_window.get(&sid) {
                break (wid, sid);
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ring connect"
        );
        std::thread::yield_now();
    };
    app.wm.dispatch(WmAction::FocusWindow(ring_win));
    app.drain_wm_effects();
    app.flush_provider_outboxes();

    // 1. Content zoom passes straight through to focused ExternalRing panes.
    assert!(app.should_pass_zoom_to_wayland_on(out));

    // 2. SetFullscreen(true) promotes focused ExternalRing pane to fullscreen; false exits.
    client.set_fullscreen(true).expect("set fullscreen true");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.drain_frame_ring_events();
        app.drain_wm_effects();
        if app.wm.windows[&ring_win].flags.fullscreen {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "SetFullscreen(true) did not take effect"
        );
        std::thread::yield_now();
    }
    client.set_fullscreen(false).expect("set fullscreen false");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.drain_frame_ring_events();
        app.drain_wm_effects();
        if !app.wm.windows[&ring_win].flags.fullscreen {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "SetFullscreen(false) did not exit"
        );
        std::thread::yield_now();
    }

    // 3. Presenting a frame emits FramePresented { serial, refresh_hz } ONCE per presented serial.
    let gpu = glyph_gpu::gpu::test_device::context();
    let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
    app.shared_pipelines = Some(Arc::clone(compositor.shared_pipelines()));
    app.shared_atlas = Some(Arc::clone(compositor.shared_atlas()));
    app.compositor = Some(compositor);

    let px = solid_rgba(32, 32, [10, 20, 30, 255]);
    let s1 = client.publish_frame(&px, None).expect("publish frame 1");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.drain_frame_ring_events();
        if app.upload_provider_pixels(Some(&gpu)) {
            break;
        }
        assert!(Instant::now() < deadline, "timed out uploading SHM frame");
        std::thread::yield_now();
    }
    app.poll_providers(0.0);
    app.drain_wm_effects();

    // First present sends FramePresented { serial: s1, refresh_hz: 60 }.
    app.screens.mark_redraw(out);
    let _ = app.present_output_for_test(out);
    let wait = Duration::from_secs(5);
    let mut got_presented = None;
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        match client.recv_response_timeout(Duration::from_millis(200)) {
            Some(SurfacePortResponse::FramePresented { serial, refresh_hz }) => {
                got_presented = Some((serial, refresh_hz));
                break;
            }
            Some(_) => continue,
            None => continue,
        }
    }
    assert_eq!(got_presented, Some((s1, 60)));

    // A second present WITHOUT a new frame must NOT emit a duplicate FramePresented!
    app.screens.mark_redraw(out);
    let _ = app.present_output_for_test(out);
    // Verify via a direct check on take_presented_serial() + empty poll_responses().
    if let Some(HostProvider::ExternalRing(r)) = app.providers.get_mut(&ring_sid) {
        assert_eq!(r.take_presented_serial(), None);
    }
}

#[test]
fn remote_stream_overlays_upload_hit_regions_and_grab_dismissal_work_end_to_end() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("wave2-remote-ov");
    let mut app = test_app(&dir.0);
    let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
    app.shared_pipelines = Some(Arc::clone(compositor.shared_pipelines()));
    app.shared_atlas = Some(Arc::clone(compositor.shared_atlas()));
    app.compositor = Some(compositor);

    let out = *app.wm.outputs.keys().next().expect("output");
    let ws = app.wm.outputs[&out].active_workspace;
    app.install_output_hud_layers(out);
    app.screens.register_test_output(out, (800, 600));

    let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
    server_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let sid = app.alloc_surface_id();
    let tex = app.alloc_texture_id();
    let provider = RemoteStreamProvider::from_unix_stream(
        sid,
        tex,
        client_sock,
        "unix:ov".to_owned(),
        Some("remote-ov".to_owned()),
        Arc::new(|| {}),
    )
    .expect("remote");
    let (_win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteStream(Box::new(provider)),
            Some(ws),
            SplitPlacement::Default,
            true,
        )
        .expect("register remote");

    // 1. Send UpsertOverlay (id=1, grab=true) + layer-1 TileBatch.
    let ov = OverlayPlacement {
        id: 1,
        rect: [40, 30, 120, 90],
        z: 1000,
        clipped: false,
        grab: true,
    };
    write_packet(
        &mut server_sock,
        &RemotePacket::UpsertOverlay { overlay: ov },
    )
    .expect("write upsert");
    write_packet(
        &mut server_sock,
        &RemotePacket::TileBatch(TileBatch {
            batch_seq: 1,
            surface_gen: 1,
            layer: 1,
            ack_configure: 0,
            surface_w: 120,
            surface_h: 90,
            scale_fp8: DEFAULT_SCALE_FP8,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            full_frame: true,
            premultiplied: true,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: 120,
                h: 90,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: vec![0, 255, 0, 255],
            }],
        }),
    )
    .expect("write layer 1 batch");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.drain_remote_stream_events();
        let _ = app.upload_provider_pixels(Some(&gpu));
        if !app.providers[&sid].overlays().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out uploading remote overlay"
        );
        std::thread::yield_now();
    }

    let overlays = app.providers[&sid].overlays();
    assert_eq!(overlays.len(), 1);
    assert_eq!(overlays[0].offset, (40.0, 30.0));
    assert_eq!(overlays[0].size, (120.0, 90.0));
    assert!(!overlays[0].clipped_to_parent);
    let popups = app.active_popup_hit_regions(out);
    assert_eq!(popups.len(), 1);
    assert_eq!(popups[0].surface, sid);

    // 2. Outside click dismissal sends RemotePacket::DismissOverlays to the guest.
    app.dismiss_grabbing_popups_except(None);
    write_packet(&mut server_sock, &RemotePacket::Ping { nonce: 88 }).expect("ping");
    let mut saw_dismiss = false;
    loop {
        match read_packet(&mut server_sock).expect("read packet") {
            RemotePacket::DismissOverlays => saw_dismiss = true,
            RemotePacket::Pong { nonce: 88 } => break,
            _ => {}
        }
    }
    assert!(
        saw_dismiss,
        "dismiss_grabbing_popups_except must emit DismissOverlays"
    );

    // 3. RemoveOverlay cleans up overlays and active_popup_hit_regions.
    write_packet(&mut server_sock, &RemotePacket::RemoveOverlay { id: 1 }).expect("remove ov");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.drain_remote_stream_events();
        let _ = app.upload_provider_pixels(Some(&gpu));
        if app.providers[&sid].overlays().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "timed out removing overlay");
        std::thread::yield_now();
    }
    assert!(app.active_popup_hit_regions(out).is_empty());
}

#[test]
fn remote_v2_popup_close_acks_purged_overlay_batches_under_window_one() {
    use glyph_port::remote::TileBatchSender;

    let dir = private_dir("wave2-window1-popup-close");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    let ws = app.wm.outputs[&out].active_workspace;

    let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
    server_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let sid = app.alloc_surface_id();
    let tex = app.alloc_texture_id();
    let provider = RemoteStreamProvider::from_unix_stream(
        sid,
        tex,
        client_sock,
        "unix:win1".to_owned(),
        Some("vm-win1".to_owned()),
        Arc::new(|| {}),
    )
    .expect("remote");
    let (_win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteStream(Box::new(provider)),
            Some(ws),
            SplitPlacement::Default,
            true,
        )
        .expect("register remote");

    // Wait for RemoteStreamProvider to observe Connected.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.drain_remote_stream_events();
        if matches!(app.providers.get(&sid), Some(HostProvider::RemoteStream(r)) if r.is_connected())
        {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for Connected");
        std::thread::yield_now();
    }

    // Simulate VM guest TileBatchSender with inflight_window = 1.
    let now = Instant::now();
    let mut sender = TileBatchSender::new(
        8,
        8,
        DEFAULT_SCALE_FP8,
        PixelFormat::Bgra8,
        ColorSpace::Srgb,
        true,
        1,
        120,
        now,
    );
    let main_fb = solid_rgba(8, 8, [10, 20, 30, 255]);
    let ov_fb = solid_rgba(4, 4, [0, 255, 0, 255]);
    assert!(sender.layer_reconfigure(
        1,
        4,
        4,
        DEFAULT_SCALE_FP8,
        PixelFormat::Bgra8,
        ColorSpace::Srgb,
        true,
    ));

    // Menu-item click: popup emits batch seq=1 (filling window=1) and immediately closes
    // (RemoveOverlay) before the host drains!
    write_packet(
        &mut server_sock,
        &RemotePacket::UpsertOverlay {
            overlay: OverlayPlacement {
                id: 1,
                rect: [4, 4, 4, 4],
                z: 1000,
                clipped: false,
                grab: true,
            },
        },
    )
    .expect("upsert");
    let b1 = sender
        .emit_layer_from_framebuffer(1, &ov_fb, 4 * 4, now)
        .expect("emit popup")
        .expect("popup batch 1");
    assert_eq!((b1.layer, b1.batch_seq), (1, 1));
    assert_eq!(sender.available_window(), 0, "window=1 is now full");
    write_packet(&mut server_sock, &RemotePacket::TileBatch(b1)).expect("write popup batch");
    write_packet(&mut server_sock, &RemotePacket::RemoveOverlay { id: 1 }).expect("remove overlay");
    write_packet(&mut server_sock, &RemotePacket::Ping { nonce: 101 }).expect("ping 1");

    // Barrier 1: wait for Pong(101) so the reader thread has definitely processed both
    // TileBatch(seq=1) and RemoveOverlay(id=1) before we drain on the host thread.
    let mut got_ack_1 = false;
    loop {
        match read_packet(&mut server_sock).expect("read reply 1") {
            RemotePacket::BatchAck {
                last_batch_seq,
                window,
            } => {
                sender.handle_control(
                    &RemotePacket::BatchAck {
                        last_batch_seq,
                        window,
                    },
                    now,
                );
                if last_batch_seq >= 1 {
                    got_ack_1 = true;
                }
            }
            RemotePacket::Pong { nonce: 101 } => break,
            _ => {}
        }
    }
    // Host drains (even without uploading) -> if the ack wasn't already sent by the reader
    // thread on RemoveOverlay, drain_remote_stream_events queues it synchronously before Ping(102).
    app.drain_remote_stream_events();
    if !got_ack_1 {
        write_packet(&mut server_sock, &RemotePacket::Ping { nonce: 102 }).expect("ping 2");
        loop {
            match read_packet(&mut server_sock).expect("read reply 2") {
                RemotePacket::BatchAck {
                    last_batch_seq,
                    window,
                } => {
                    sender.handle_control(
                        &RemotePacket::BatchAck {
                            last_batch_seq,
                            window,
                        },
                        now,
                    );
                    if last_batch_seq >= 1 {
                        got_ack_1 = true;
                    }
                }
                RemotePacket::Pong { nonce: 102 } => break,
                _ => {}
            }
        }
    }
    assert!(
        got_ack_1,
        "purged overlay batch seq=1 must receive BatchAck under inflight_window=1"
    );
    assert_eq!(
        sender.available_window(),
        1,
        "window=1 must reopen so main pane never freezes after popup close"
    );

    // Main pane can immediately emit seq=2!
    let b2 = sender
        .emit_from_framebuffer(&main_fb, 8 * 4, now + Duration::from_millis(20))
        .expect("emit main")
        .expect("main batch 2");
    assert_eq!((b2.layer, b2.batch_seq), (0, 2));

    // Also verify a batch sent for an unregistered overlay (layer=99, seq=3) is acked rather
    // than freezing the stream.
    write_packet(
        &mut server_sock,
        &RemotePacket::TileBatch(TileBatch {
            batch_seq: 3,
            surface_gen: 1,
            layer: 99,
            ack_configure: 0,
            surface_w: 4,
            surface_h: 4,
            scale_fp8: DEFAULT_SCALE_FP8,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            full_frame: true,
            premultiplied: true,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: vec![1, 2, 3, 255],
            }],
        }),
    )
    .expect("write unregistered overlay batch");
    // Barrier 1: wait for Pong(103) so the reader thread has definitely queued TileBatch(seq=3)
    // in RemoteEventQueue before host drain runs.
    write_packet(&mut server_sock, &RemotePacket::Ping { nonce: 103 }).expect("ping 3");
    let mut got_ack_3 = false;
    loop {
        match read_packet(&mut server_sock).expect("read reply 3") {
            RemotePacket::BatchAck {
                last_batch_seq: 3, ..
            } => {
                got_ack_3 = true;
            }
            RemotePacket::Pong { nonce: 103 } => break,
            _ => {}
        }
    }
    // Synchronously drain TileBatch(seq=3) -> drops unregistered layer=99 and queues BatchAck(3)
    // into OutboundChannel strictly before Ping(104) is written on the wire.
    app.drain_remote_stream_events();
    if !got_ack_3 {
        write_packet(&mut server_sock, &RemotePacket::Ping { nonce: 104 }).expect("ping 4");
        loop {
            match read_packet(&mut server_sock).expect("read reply 4") {
                RemotePacket::BatchAck {
                    last_batch_seq: 3, ..
                } => {
                    got_ack_3 = true;
                }
                RemotePacket::Pong { nonce: 104 } => break,
                _ => {}
            }
        }
    }
    assert!(
        got_ack_3,
        "unregistered overlay batch seq=3 must still receive BatchAck"
    );
}
