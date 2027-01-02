use glyph_port::Modifiers;
#[cfg(target_os = "linux")]
use glyph_wm::{ConfigureSerial, WindowStateFlags};

use super::*;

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
        "mpv".to_owned(),
        "mpv".to_owned(),
        Instant::now(),
    )
}

fn shm(width: u32, height: u32) -> ShmFrame {
    ShmFrame {
        damage: Vec::new(),
        width,
        height,
        stride: width * 4,
        format: ShmFormat::Argb8888,
        data: vec![0x80; (width * height * 4) as usize],
        logical_size: None,
        src_crop: None,
        input_region: None,
    }
}

#[cfg(target_os = "linux")]
fn dmabuf(buffer_id: u32, width: u32, height: u32) -> DmabufFrame {
    DmabufFrame {
        buffer_id,
        commit_id: u64::from(buffer_id) + 100,
        width,
        height,
        drm_format: glyph_port::DRM_FORMAT_XRGB8888,
        modifier: 0,
        stride: width * 4,
        offset: 0,
        fd: std::fs::File::open("/dev/null").expect("/dev/null").into(),
        acquire_fence: None,
        premultiplied: false,
        logical_size: None,
        src_crop: None,
        input_region: None,
        damage: Vec::new(),
    }
}

#[cfg(target_os = "linux")]
fn done(cmds: &[WaylandCommand]) -> Vec<(u32, u32)> {
    cmds.iter()
        .filter_map(|c| match c {
            WaylandCommand::BufferDone {
                surface, buffer_id, ..
            } => Some((surface.object_id, *buffer_id)),
            _ => None,
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn retired(bufs: &[(SurfaceKey, u32, u64)]) -> Vec<(u32, u32)> {
    bufs.iter().map(|(s, bid, _)| (s.object_id, *bid)).collect()
}

fn input(event: SurfaceInput) -> CompositorMessage {
    CompositorMessage::Input {
        surface: SurfaceId(40),
        event,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn dmabuf_take_present_and_buffer_done_lifecycle() {
    let mut p = provider();
    let _ = p.poll(0.0);
    p.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(40),
        configure: WindowConfigure {
            serial: ConfigureSerial(5),
            width: 64.0,
            height: 32.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    let _ = p.take_commands();
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(3),
        frame: dmabuf(11, 64, 32),
    });
    let msgs = p.poll(0.0);
    assert!(msgs.iter().any(|m| matches!(
        m,
        SurfaceMessage::Commit {
            ack_configure: Some(ConfigureSerial(5)),
            committed_size: (64.0, 32.0),
            ..
        }
    )));
    assert!(p.take_pixel_frame().is_none());
    let h = p.take_gpu_surface().expect("dmabuf pending");
    assert_eq!(h.size_px(), (64, 32));
    assert!(p.take_gpu_surface().is_none());
    assert!(p.external_texture().is_none(), "nothing presented yet");
    p.mark_gpu_presented(64, 32, false);
    assert_eq!(p.dmabuf_frames_presented(), 1);
    let desc = p.external_texture().expect("presented");
    assert_eq!(
        (desc.texture_id, desc.width, desc.height, desc.premultiplied),
        (900, 64, 32, false)
    );
    assert!(
        done(&p.take_commands()).is_empty(),
        "the shown buffer is held"
    );

    // Two frames before the next take: the superseded one goes back at once.
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(3),
        frame: dmabuf(12, 64, 32),
    });
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(3),
        frame: dmabuf(13, 64, 32),
    });
    assert_eq!(done(&p.take_commands()), [(3, 12)]);
    assert!(p.take_gpu_surface().is_some());
    assert!(
        done(&p.take_commands()).is_empty(),
        "11 stays until 13 is shown"
    );
    p.mark_gpu_presented(64, 32, false);
    // Replaced displayed buffer goes to `retired_buffers` (waits for GPU completion), NOT immediate outbox!
    assert!(
        done(&p.take_commands()).is_empty(),
        "displayed buffer must wait for GPU submit completion"
    );
    assert_eq!(retired(&p.take_retired_buffers()), [(3, 11)]);
    assert_eq!(p.dmabuf_frames_presented(), 2);

    // A taken frame never reported presented is released immediately by the next take.
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(3),
        frame: dmabuf(14, 64, 32),
    });
    let _ = p.take_gpu_surface();
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(3),
        frame: dmabuf(15, 64, 32),
    });
    let _ = p.take_gpu_surface();
    assert_eq!(done(&p.take_commands()), [(3, 14)]);

    // Close: unsampled in-flight (15) releases immediately; displayed (13) retires for GPU wait.
    p.handle_message(CompositorMessage::CloseRequested {
        surface: SurfaceId(40),
    });
    let cmds = p.take_commands();
    assert_eq!(done(&cmds), [(3, 15)]);
    assert_eq!(retired(&p.take_retired_buffers()), [(3, 13)]);
    assert!(cmds
        .iter()
        .any(|c| matches!(c, WaylandCommand::CloseToplevel { .. })));
}

#[cfg(target_os = "linux")]
#[test]
fn dmabuf_failed_import_releases_immediately_and_cancels_commit() {
    let mut p = provider();
    let _ = p.poll(0.0);
    p.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(40),
        configure: WindowConfigure {
            serial: ConfigureSerial(9),
            width: 64.0,
            height: 32.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    let _ = p.take_commands();
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(3),
        frame: dmabuf(21, 64, 32),
    });
    assert!(p.take_gpu_surface().is_some());
    p.mark_gpu_import_failed();
    assert_eq!(done(&p.take_commands()), [(3, 21)]);
    assert!(
        p.poll(0.0)
            .into_iter()
            .all(|m| !matches!(m, SurfaceMessage::Commit { .. })),
        "failed GPU import must not emit Commit or consume AckConfigure"
    );
    // Next valid SHM frame still acknowledges ConfigureSerial(9) with a monotonic serial.
    p.handle_wayland_event(WaylandEvent::CommitShm {
        surface: key(3),
        frame: shm(64, 32),
    });
    let msgs = p.poll(0.0);
    let s1 = msgs
        .iter()
        .find_map(|m| match m {
            SurfaceMessage::Commit {
                serial,
                ack_configure: Some(ConfigureSerial(9)),
                ..
            } => Some(*serial),
            _ => None,
        })
        .expect("SHM commit carries preserved ack");
    // Switching back to DMA-BUF advances the same monotonic serial (never regresses).
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(3),
        frame: dmabuf(22, 64, 32),
    });
    let _ = p.take_gpu_surface();
    p.mark_gpu_presented(64, 32, false);
    let s2 = p
        .poll(0.0)
        .iter()
        .find_map(|m| match m {
            SurfaceMessage::Commit { serial, .. } => Some(*serial),
            _ => None,
        })
        .expect("DMA-BUF commit");
    assert!(
        s2 > s1,
        "commit serial must stay monotonic across SHM<->DMA-BUF"
    );
}

#[test]
fn manager_routes_popups_and_subsurfaces_to_their_toplevel() {
    let mut m = WaylandManager::disabled();
    assert!(!m.dmabuf_enabled());
    m.bind(key(3), SurfaceId(40));
    let to_40 = |r: WaylandRoute| matches!(r, WaylandRoute::Surface(SurfaceId(40), _));
    assert!(to_40(m.route(WaylandEvent::PopupNew {
        surface: key(7),
        parent: key(3),
        x: 1,
        y: 2,
        width: 3,
        height: 4,
        grab: true,
    })));
    // A nested popup and a subsurface of the popup resolve to the same toplevel.
    assert!(to_40(m.route(WaylandEvent::PopupNew {
        surface: key(8),
        parent: key(7),
        x: 0,
        y: 0,
        width: 3,
        height: 4,
        grab: true,
    })));
    assert!(to_40(m.route(WaylandEvent::SubsurfaceTree {
        parent: key(7),
        stack: vec![None, Some((key(9), (1, 2)))],
    })));
    for k in [7, 8, 9] {
        assert!(to_40(m.route(WaylandEvent::CommitShm {
            surface: key(k),
            frame: shm(2, 2),
        })));
        assert!(to_40(
            m.route(WaylandEvent::FrameRequested { surface: key(k) })
        ));
    }
    assert!(to_40(m.route(WaylandEvent::PopupMoved {
        surface: key(7),
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    })));
    assert_eq!(m.root_of(key(9)), key(3));
    // Closing the popup forgets it and its subsurfaces.
    assert!(to_40(
        m.route(WaylandEvent::PopupClosed { surface: key(7) })
    ));
    assert!(matches!(
        m.route(WaylandEvent::CommitShm {
            surface: key(9),
            frame: shm(2, 2),
        }),
        WaylandRoute::Ignore
    ));
    // A tree that drops a subsurface forgets it.
    assert!(to_40(m.route(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![Some((key(5), (0, 0))), None],
    })));
    assert_eq!(m.root_of(key(5)), key(3));
    assert!(to_40(m.route(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![None],
    })));
    assert_eq!(m.root_of(key(5)), key(5));
    assert!(matches!(
        m.route(WaylandEvent::SelectionChanged {
            text: "hi".to_owned()
        }),
        WaylandRoute::SelectionChanged(t) if t == "hi"
    ));
    assert!(matches!(
        m.route(WaylandEvent::CursorShape {
            client: ClientId(1),
            shape: 4
        }),
        WaylandRoute::CursorShape(ClientId(1), 4)
    ));
    // The toplevel's close forgets its remaining children.
    assert!(to_40(m.route(WaylandEvent::PopupNew {
        surface: key(20),
        parent: key(3),
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        grab: false,
    })));
    // A second toplevel with a subsurface: its tree survives the first one's close.
    m.bind(key(50), SurfaceId(41));
    assert!(matches!(
        m.route(WaylandEvent::SubsurfaceTree {
            parent: key(50),
            stack: vec![None, Some((key(51), (0, 0)))],
        }),
        WaylandRoute::Surface(SurfaceId(41), _)
    ));
    assert!(matches!(
        m.route(WaylandEvent::ToplevelClosed { surface: key(3) }),
        WaylandRoute::Closed(ref s) if s == &[SurfaceId(40)]
    ));
    assert_eq!(m.root_of(key(20)), key(20));
    assert_eq!(m.root_of(key(51)), key(50));
    // Its next tree drops the subsurface: forgotten (needs the surviving record).
    let _ = m.route(WaylandEvent::SubsurfaceTree {
        parent: key(50),
        stack: vec![None],
    });
    assert_eq!(m.root_of(key(51)), key(51));
}

/// Two subsurfaces (one below, one above), a grabbing popup with a CSD shadow, all uploaded.
fn dressed_provider() -> (WaylandSurfaceProvider, Vec<ChildSurfaceUpload>) {
    let mut p = provider();
    p.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(40),
        focused: true,
    });
    p.handle_wayland_event(WaylandEvent::WindowGeometry {
        surface: key(3),
        x: 10,
        y: 20,
        width: 800,
        height: 600,
    });
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![Some((key(5), (0, 0))), None, Some((key(6), (30, 40)))],
    });
    p.handle_wayland_event(WaylandEvent::CommitShm {
        surface: key(5),
        frame: shm(820, 640),
    });
    p.handle_wayland_event(WaylandEvent::CommitShm {
        surface: key(6),
        frame: shm(16, 8),
    });
    p.handle_wayland_event(WaylandEvent::PopupNew {
        surface: key(7),
        parent: key(3),
        x: 100,
        y: 50,
        width: 40,
        height: 20,
        grab: true,
    });
    p.handle_wayland_event(WaylandEvent::WindowGeometry {
        surface: key(7),
        x: 4,
        y: 4,
        width: 40,
        height: 20,
    });
    p.handle_wayland_event(WaylandEvent::CommitShm {
        surface: key(7),
        frame: shm(48, 28),
    });
    let mut next = 2000;
    let uploads = p.take_child_uploads(&mut || {
        next += 1;
        next
    });
    for u in &uploads {
        let ChildContent::Pixels(f) = &u.content else {
            panic!("pixels expected");
        };
        p.mark_child_presented(u.surface_key, f.width, f.height, f.premultiplied);
    }
    (p, uploads)
}

#[test]
fn overlays_stack_subsurfaces_around_the_toplevel_and_popups_above() {
    let (p, uploads) = dressed_provider();
    let ids: Vec<(u32, u64)> = uploads
        .iter()
        .map(|u| (u.surface_key.object_id, u.texture_id))
        .collect();
    assert_eq!(ids.len(), 3);
    let tex = |k: u32| ids.iter().find(|(o, _)| *o == k).unwrap().1;
    let ov = p.overlays();
    type Row = (u64, (f32, f32), (u32, u32), bool, i32);
    let got: Vec<Row> = ov
        .iter()
        .map(|o| {
            (
                o.texture_id,
                o.offset,
                o.size_px,
                o.clipped_to_parent,
                o.z_order,
            )
        })
        .collect();
    // The SHM toplevel is cropped to its geometry at (10, 20): subsurface offsets shift by it.
    // The popup sits at (100, 50) from the window geometry, minus its own 4px shadow.
    assert_eq!(
        got,
        [
            (tex(5), (-10.0, -20.0), (820, 640), true, -1),
            (tex(6), (20.0, 20.0), (16, 8), true, 1),
            (tex(7), (96.0, 46.0), (48, 28), false, 1000),
        ]
    );
}

#[test]
fn popup_pointer_hits_and_outside_click_dismisses() {
    let (mut p, uploads) = dressed_provider();
    let cmds = p.take_commands();
    assert!(
        cmds.iter().any(
            |c| matches!(c, WaylandCommand::KeyboardFocus { surface: Some(k) } if *k == key(7))
        ),
        "a grabbing popup takes the keyboard: {cmds:?}"
    );
    // Inside the popup (its geometry spans 100..140 x 50..70): popup-local coordinates.
    p.handle_message(input(SurfaceInput::PointerMotion {
        x: 110.0,
        y: 60.0,
        mods: Modifiers::default(),
    }));
    p.handle_message(input(SurfaceInput::PointerButton {
        button: MouseButton::Left,
        pressed: true,
        x: 110.0,
        y: 60.0,
        mods: Modifiers::default(),
    }));
    let cmds = p.take_commands();
    assert!(
        matches!(
            cmds[0],
            WaylandCommand::PointerEnter { surface, x, y } if surface == key(7) && (x, y) == (14.0, 14.0)
        ),
        "{cmds:?}"
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        WaylandCommand::PointerButton { surface, pressed: true, .. } if *surface == key(7)
    )));
    p.handle_message(input(SurfaceInput::PointerButton {
        button: MouseButton::Left,
        pressed: false,
        x: 110.0,
        y: 60.0,
        mods: Modifiers::default(),
    }));
    let _ = p.take_commands();
    // Animated menus keep getting frame callbacks.
    p.frame_done(7);
    let cmds = p.take_commands();
    assert!(cmds
        .iter()
        .any(|c| matches!(c, WaylandCommand::FrameDone { surface, .. } if *surface == key(7))));
    assert!(cmds
        .iter()
        .any(|c| matches!(c, WaylandCommand::FrameDone { surface, .. } if *surface == key(3))));

    // A press outside dismisses the grab and reaches nobody; so does its release.
    for pressed in [true, false] {
        p.handle_message(input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed,
            x: 500.0,
            y: 500.0,
            mods: Modifiers::default(),
        }));
    }
    let cmds = p.take_commands();
    assert!(
        matches!(cmds.as_slice(), [WaylandCommand::DismissPopup { surface }] if *surface == key(7)),
        "{cmds:?}"
    );

    // The server confirms: keyboard back to the toplevel, its texture is stale, and the
    // pointer re-enters the toplevel (CSD crop offset added back).
    p.handle_wayland_event(WaylandEvent::PopupClosed { surface: key(7) });
    let cmds = p.take_commands();
    assert!(cmds
        .iter()
        .any(|c| matches!(c, WaylandCommand::KeyboardFocus { surface: Some(k) } if *k == key(3))));
    let popup_tex = uploads
        .iter()
        .find(|u| u.surface_key == key(7))
        .unwrap()
        .texture_id;
    assert_eq!(p.stale_child_texture_ids(), [popup_tex]);
    assert_eq!(p.overlays().len(), 2);
    p.handle_message(input(SurfaceInput::PointerMotion {
        x: 110.0,
        y: 60.0,
        mods: Modifiers::default(),
    }));
    let cmds = p.take_commands();
    assert!(
        matches!(
            cmds[0],
            WaylandCommand::PointerEnter { surface, x, y } if surface == key(3) && (x, y) == (120.0, 80.0)
        ),
        "{cmds:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn child_dmabuf_frames_are_held_until_replaced_on_screen() {
    let mut p = provider();
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![None, Some((key(6), (0, 0)))],
    });
    let mut alloc = || 77;
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(6),
        frame: dmabuf(31, 8, 8),
    });
    let up = p.take_child_uploads(&mut alloc);
    assert!(matches!(
        up.as_slice(),
        [ChildSurfaceUpload {
            texture_id: 77,
            content: ChildContent::Gpu(_),
            ..
        }]
    ));
    p.mark_child_presented(key(6), 8, 8, false);
    // Superseded before upload: released at once.
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(6),
        frame: dmabuf(32, 8, 8),
    });
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(6),
        frame: dmabuf(33, 8, 8),
    });
    assert_eq!(done(&p.take_commands()), [(6, 32)]);
    let _ = p.take_child_uploads(&mut alloc);
    assert!(done(&p.take_commands()).is_empty());
    p.mark_child_presented(key(6), 8, 8, false);
    assert!(done(&p.take_commands()).is_empty());
    assert_eq!(retired(&p.take_retired_buffers()), [(6, 31)]);
    // The subsurface leaves the tree: its shown buffer retires for GPU completion, its texture is stale.
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![None],
    });
    assert!(done(&p.take_commands()).is_empty());
    assert_eq!(retired(&p.take_retired_buffers()), [(6, 33)]);
    assert_eq!(p.stale_child_texture_ids(), [77]);
}

#[test]
fn deep_subsurface_teardown_and_nested_popup_cascade_clean_all_textures() {
    let mut p = provider();
    // Depth-3 subsurface chain: 3 -> 10 -> 11 -> 12.
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![None, Some((key(10), (0, 0)))],
    });
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(10),
        stack: vec![None, Some((key(11), (0, 0)))],
    });
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(11),
        stack: vec![None, Some((key(12), (0, 0)))],
    });
    for id in [10, 11, 12] {
        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(id),
            frame: shm(8, 8),
        });
    }
    let mut next_tex = 500u64;
    for u in p.take_child_uploads(&mut || {
        next_tex += 1;
        next_tex
    }) {
        p.mark_child_presented(u.surface_key, 8, 8, false);
    }
    // Detaching root child 10 must BFS-reclaim 10, 11, AND depth-3 child 12!
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![None],
    });
    let mut stale = p.stale_child_texture_ids();
    stale.sort_unstable();
    assert_eq!(stale, [501, 502, 503]);

    // Nested popup chain: 3 -> popup 20 -> child popup 21.
    p.handle_wayland_event(WaylandEvent::PopupNew {
        surface: key(20),
        parent: key(3),
        x: 10,
        y: 10,
        width: 50,
        height: 50,
        grab: true,
    });
    p.handle_wayland_event(WaylandEvent::PopupNew {
        surface: key(21),
        parent: key(20),
        x: 5,
        y: 5,
        width: 30,
        height: 30,
        grab: true,
    });
    assert_eq!(p.popup_overlay_rects().len(), 2);
    // Closing parent popup 20 must cascade-remove child popup 21 too.
    p.handle_wayland_event(WaylandEvent::PopupClosed { surface: key(20) });
    assert!(p.popup_overlay_rects().is_empty());
}

#[test]
fn cursor_shapes_and_mpv_argv() {
    use winit::window::CursorIcon;
    assert_eq!(wayland_cursor_shape_to_winit(1), CursorIcon::Default);
    assert_eq!(wayland_cursor_shape_to_winit(4), CursorIcon::Pointer);
    assert_eq!(wayland_cursor_shape_to_winit(9), CursorIcon::Text);
    assert_eq!(wayland_cursor_shape_to_winit(29), CursorIcon::NwseResize);
    assert_eq!(wayland_cursor_shape_to_winit(34), CursorIcon::ZoomOut);
    assert_eq!(wayland_cursor_shape_to_winit(0), CursorIcon::Default);
    assert_eq!(wayland_cursor_shape_to_winit(35), CursorIcon::Default);
    // Every protocol shape but `default` maps to a distinct icon.
    let mut icons: Vec<CursorIcon> = (2..=34).map(wayland_cursor_shape_to_winit).collect();
    icons.sort_by_key(|i| format!("{i:?}"));
    icons.dedup();
    assert_eq!(icons.len(), 33);
    assert!(!icons.contains(&CursorIcon::Default));
    assert_eq!(
        mpv_launch_argv(true),
        ["mpv", "--player-operation-mode=pseudo-gui", "--vo=gpu"]
    );
    assert_eq!(
        mpv_launch_argv(false),
        ["mpv", "--player-operation-mode=pseudo-gui", "--vo=wlshm"]
    );
}
