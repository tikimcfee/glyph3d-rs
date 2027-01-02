use glyph_port::Modifiers;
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
        "app".to_owned(),
        "app".to_owned(),
        Instant::now(),
    )
}

fn configure(p: &mut WaylandSurfaceProvider, width: f32, height: f32) {
    p.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(40),
        configure: WindowConfigure {
            serial: ConfigureSerial(1),
            width,
            height,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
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

fn op(x: i32, y: i32, width: i32, height: i32, add: bool) -> InputRegionOp {
    InputRegionOp {
        x,
        y,
        width,
        height,
        add,
    }
}

/// Commits `frame` on the toplevel and presents it the way the app does.
fn present_shm(p: &mut WaylandSurfaceProvider, frame: ShmFrame) -> PixelFrame {
    p.handle_wayland_event(WaylandEvent::CommitShm {
        surface: key(3),
        frame,
    });
    let pf = p.take_pixel_frame().expect("frame");
    p.mark_shm_presented(&pf);
    pf
}

/// Commits `frame` on child `k` and presents every pending child upload.
fn present_child(p: &mut WaylandSurfaceProvider, k: u32, frame: ShmFrame) {
    p.handle_wayland_event(WaylandEvent::CommitShm {
        surface: key(k),
        frame,
    });
    let mut next = 5000;
    for u in p.take_child_uploads(&mut || {
        next += 1;
        next
    }) {
        let ChildContent::Pixels(f) = &u.content else {
            panic!("pixels expected");
        };
        p.mark_child_presented(u.surface_key, f.width, f.height, f.premultiplied);
    }
}

fn input(event: SurfaceInput) -> CompositorMessage {
    CompositorMessage::Input {
        surface: SurfaceId(40),
        event,
    }
}

fn motion(p: &mut WaylandSurfaceProvider, x: f32, y: f32) -> Vec<WaylandCommand> {
    p.take_commands();
    p.handle_message(input(SurfaceInput::PointerMotion {
        x,
        y,
        mods: Modifiers::default(),
    }));
    p.take_commands()
}

/// `(enter or motion surface object id, x, y)` and any leave, in order, as plain tuples.
fn pointer(cmds: &[WaylandCommand]) -> Vec<(&'static str, u32, f64, f64)> {
    cmds.iter()
        .filter_map(|c| match c {
            WaylandCommand::PointerEnter { surface, x, y } => {
                Some(("enter", surface.object_id, *x, *y))
            }
            WaylandCommand::PointerMotion { surface, x, y, .. } => {
                Some(("motion", surface.object_id, *x, *y))
            }
            WaylandCommand::PointerLeave { surface } => {
                Some(("leave", surface.object_id, 0.0, 0.0))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn region_contains_applies_ops_in_order_inside_the_surface() {
    let (w, h) = (100.0, 50.0);
    assert!(region_contains(None, w, h, 0.0, 0.0));
    assert!(region_contains(None, w, h, 99.5, 49.5));
    assert!(!region_contains(None, w, h, 100.0, 10.0));
    assert!(!region_contains(None, w, h, -0.5, 10.0));
    assert!(!region_contains(None, w, h, f64::NAN, 10.0));
    // Empty region: click-through.
    assert!(!region_contains(Some(&[]), w, h, 10.0, 10.0));
    // Add the whole surface, punch a hole, re-add a dot inside the hole.
    let ops = [
        op(0, 0, 100, 50, true),
        op(10, 10, 20, 20, false),
        op(15, 15, 2, 2, true),
    ];
    assert!(region_contains(Some(&ops), w, h, 5.0, 5.0));
    assert!(!region_contains(Some(&ops), w, h, 12.0, 12.0));
    assert!(region_contains(Some(&ops), w, h, 16.0, 16.0));
    // A region larger than the surface is still clipped to it.
    let big = [op(-50, -50, 500, 500, true)];
    assert!(!region_contains(Some(&big), w, h, 120.0, 10.0));
}

#[test]
fn hidpi_shm_buffer_fills_its_logical_window() {
    let mut p = provider();
    configure(&mut p, 800.0, 600.0);
    let mut f = shm(1600, 1200);
    f.logical_size = Some((800, 600));
    let pf = present_shm(&mut p, f);
    // Uploaded whole (no CPU crop at scale 2), shown at 2 texels per logical px.
    assert_eq!((pf.width, pf.height), (1600, 1200));
    let desc = p.external_texture().unwrap();
    assert_eq!((desc.width, desc.height), (1600, 1200));
    assert_eq!(desc.expect_px, (1600, 1200));
    assert_eq!(p.texture_src_rect(), None);
    assert_eq!(p.shm_frames_presented(), 1);

    // A plain scale-1 frame goes back to 1:1.
    present_shm(&mut p, shm(800, 600));
    assert_eq!(p.external_texture().unwrap().expect_px, (800, 600));
    assert_eq!(p.texture_src_rect(), None);
    assert_eq!(p.shm_frames_presented(), 2);
}

#[test]
fn viewport_crop_and_csd_geometry_compose_into_one_src_rect() {
    let mut p = provider();
    configure(&mut p, 800.0, 600.0);
    // A 2x buffer with a 20 px (logical) CSD shadow on every side.
    p.handle_wayland_event(WaylandEvent::WindowGeometry {
        surface: key(3),
        x: 20,
        y: 20,
        width: 800,
        height: 600,
    });
    let mut f = shm(1680, 1280);
    f.logical_size = Some((840, 640));
    present_shm(&mut p, f);
    assert_eq!(p.texture_src_rect(), Some([40.0, 40.0, 1600.0, 1200.0]));
    assert_eq!(p.external_texture().unwrap().expect_px, (1600, 1200));
    // The pointer maps through the geometry origin into surface-local logical px.
    let cmds = motion(&mut p, 5.0, 6.0);
    assert_eq!(pointer(&cmds), [("enter", 3, 25.0, 26.0)]);

    // A viewport crop (buffer px) shown at a logical destination, inside the geometry.
    let mut f = shm(1000, 1000);
    f.logical_size = Some((840, 640));
    f.src_crop = Some((100.0, 50.0, 420.0, 320.0));
    present_shm(&mut p, f);
    // 0.5 texels per logical px: the geometry (20, 20, 800x600) is (10, 10, 400x300) texels
    // into the crop.
    assert_eq!(p.texture_src_rect(), Some([110.0, 60.0, 400.0, 300.0]));
    assert_eq!(p.external_texture().unwrap().expect_px, (400, 300));

    // A scale-1 frame with no crop: the CPU crops the geometry, as before.
    let pf = present_shm(&mut p, shm(840, 640));
    assert_eq!((pf.width, pf.height), (800, 600));
    assert_eq!(p.texture_src_rect(), None);
    assert_eq!(p.external_texture().unwrap().expect_px, (800, 600));
    let cmds = motion(&mut p, 5.0, 6.0);
    assert_eq!(pointer(&cmds), [("motion", 3, 25.0, 26.0)]);
}

#[cfg(target_os = "linux")]
#[test]
fn dmabuf_toplevel_crops_csd_geometry_on_the_gpu() {
    let mut p = provider();
    configure(&mut p, 800.0, 600.0);
    p.handle_wayland_event(WaylandEvent::WindowGeometry {
        surface: key(3),
        x: 20,
        y: 10,
        width: 800,
        height: 600,
    });
    p.handle_wayland_event(WaylandEvent::CommitDmabuf {
        surface: key(3),
        frame: DmabufFrame {
            buffer_id: 1,
            commit_id: 1,
            width: 840,
            height: 620,
            drm_format: glyph_port::DRM_FORMAT_XRGB8888,
            modifier: 0,
            stride: 840 * 4,
            offset: 0,
            fd: std::fs::File::open("/dev/null").expect("/dev/null").into(),
            acquire_fence: None,
            premultiplied: false,
            logical_size: Some((840, 620)),
            src_crop: None,
            input_region: Some(vec![op(20, 10, 800, 600, true)]),
            damage: Vec::new(),
        },
    });
    // Nothing shown yet: no crop reported for a texture the compositor does not hold.
    assert_eq!(p.texture_src_rect(), None);
    assert!(p.take_gpu_surface().is_some());
    p.mark_gpu_presented(840, 620, false);
    assert_eq!(p.texture_src_rect(), Some([20.0, 10.0, 800.0, 600.0]));
    assert_eq!(p.external_texture().unwrap().expect_px, (800, 600));
    assert_eq!(p.dmabuf_frames_presented(), 1);
    let cmds = motion(&mut p, 1.0, 2.0);
    assert_eq!(pointer(&cmds), [("enter", 3, 21.0, 12.0)]);
}

#[test]
fn overlays_carry_logical_size_and_viewport_crop() {
    let mut p = provider();
    present_shm(&mut p, shm(400, 300));
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![None, Some((key(6), (10, 20)))],
    });
    // A video subsurface: a 64x64 buffer, its bottom-left quadrant shown at 160x120.
    let mut f = shm(64, 64);
    f.logical_size = Some((160, 120));
    f.src_crop = Some((0.0, 32.0, 32.0, 32.0));
    present_child(&mut p, 6, f);
    let ov = p.overlays();
    assert_eq!(ov.len(), 1);
    assert_eq!(ov[0].offset, (10.0, 20.0));
    assert_eq!(ov[0].size, (160.0, 120.0));
    assert_eq!(ov[0].size_px, (64, 64));
    assert_eq!(ov[0].src_rect, Some([0.0, 32.0, 32.0, 32.0]));

    // A buffer-less viewport change applies to the shown frame.
    p.handle_wayland_event(WaylandEvent::SurfaceState {
        surface: key(6),
        logical_size: Some((32, 32)),
        src_crop: None,
        input_region: None,
    });
    let ov = p.overlays();
    assert_eq!(ov[0].size, (32.0, 32.0));
    assert_eq!(ov[0].src_rect, None);
}

#[test]
fn pointer_walks_subsurfaces_by_stacking_and_input_region() {
    let mut p = provider();
    present_shm(&mut p, shm(200, 200));
    // Below the toplevel: a full-size subsurface; above it: a 40x40 one at (50, 50) and a
    // click-through 100x100 one at (100, 100).
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![
            Some((key(5), (0, 0))),
            None,
            Some((key(6), (50, 50))),
            Some((key(7), (100, 100))),
        ],
    });
    present_child(&mut p, 5, shm(200, 200));
    present_child(&mut p, 6, shm(40, 40));
    let mut click_through = shm(100, 100);
    click_through.input_region = Some(vec![]);
    present_child(&mut p, 7, click_through);

    // On the toplevel, then onto the above subsurface (leave + enter at local coords).
    assert_eq!(
        pointer(&motion(&mut p, 10.0, 10.0)),
        [("enter", 3, 10.0, 10.0)]
    );
    assert_eq!(
        pointer(&motion(&mut p, 60.0, 70.0)),
        [("leave", 3, 0.0, 0.0), ("enter", 6, 10.0, 20.0)]
    );
    assert_eq!(
        pointer(&motion(&mut p, 61.0, 70.0)),
        [("motion", 6, 11.0, 20.0)]
    );
    // The click-through subsurface is skipped: the toplevel takes the point.
    assert_eq!(
        pointer(&motion(&mut p, 150.0, 150.0)),
        [("leave", 6, 0.0, 0.0), ("enter", 3, 150.0, 150.0)]
    );
    let (k, _, _) = p.pointer_target_at(150.0, 150.0);
    assert_eq!(k, key(3));

    // The toplevel's input region leaves its left half to the subsurface below it.
    p.handle_wayland_event(WaylandEvent::SurfaceState {
        surface: key(3),
        logical_size: Some((200, 200)),
        src_crop: None,
        input_region: Some(vec![op(100, 0, 100, 200, true)]),
    });
    assert_eq!(p.pointer_target_at(20.0, 30.0), (key(5), 20.0, 30.0));
    assert_eq!(p.pointer_target_at(150.0, 30.0), (key(3), 150.0, 30.0));
    // A button goes to the surface under it.
    p.take_commands();
    p.handle_message(input(SurfaceInput::PointerButton {
        button: MouseButton::Left,
        pressed: true,
        x: 20.0,
        y: 30.0,
        mods: Modifiers::default(),
    }));
    let cmds = p.take_commands();
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::PointerButton { surface, pressed: true, .. } if *surface == key(5)
        )),
        "{cmds:?}"
    );
    // Outside every surface: the toplevel still takes it (its window owns the slab).
    assert_eq!(p.pointer_target_at(20.0, 300.0), (key(3), 20.0, 300.0));
}

#[test]
fn popup_subsurfaces_take_input_above_the_popup_and_count_as_the_popup() {
    let mut p = provider();
    present_shm(&mut p, shm(400, 300));
    p.handle_wayland_event(WaylandEvent::PopupNew {
        surface: key(8),
        parent: key(3),
        x: 50,
        y: 40,
        width: 100,
        height: 80,
        grab: true,
    });
    present_child(&mut p, 8, shm(100, 80));
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(8),
        stack: vec![None, Some((key(9), (10, 10)))],
    });
    present_child(&mut p, 9, shm(20, 20));
    assert_eq!(p.pointer_target_at(65.0, 55.0), (key(9), 5.0, 5.0));
    assert_eq!(p.pointer_target_at(100.0, 100.0), (key(8), 50.0, 60.0));
    assert_eq!(p.pointer_target_at(300.0, 200.0), (key(3), 300.0, 200.0));
    // A press on the popup's subsurface is a press on the popup: no dismissal.
    p.take_commands();
    p.handle_message(input(SurfaceInput::PointerButton {
        button: MouseButton::Left,
        pressed: true,
        x: 65.0,
        y: 55.0,
        mods: Modifiers::default(),
    }));
    let cmds = p.take_commands();
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, WaylandCommand::DismissPopup { .. })),
        "{cmds:?}"
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        WaylandCommand::PointerButton { surface, .. } if *surface == key(9)
    )));
}

#[test]
fn manager_routes_surface_state_to_the_owning_toplevel() {
    let mut m = WaylandManager::disabled();
    m.bind(key(3), SurfaceId(40));
    let route = m.route(WaylandEvent::SurfaceState {
        surface: key(3),
        logical_size: None,
        src_crop: None,
        input_region: Some(vec![]),
    });
    assert!(matches!(
        route,
        WaylandRoute::Surface(SurfaceId(40), WaylandEvent::SurfaceState { .. })
    ));
    let route = m.route(WaylandEvent::SurfaceState {
        surface: key(99),
        logical_size: None,
        src_crop: None,
        input_region: None,
    });
    assert!(matches!(route, WaylandRoute::Ignore));
    // No server: the scale command is dropped without a panic.
    m.set_output_scale(1.5);
}

#[test]
fn implicit_pointer_grab_holds_subsurface_during_drag_and_removal_sends_leave() {
    let mut p = provider();
    present_shm(&mut p, shm(400, 300));
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![None, Some((key(10), (50, 40)))],
    });
    present_child(&mut p, 10, shm(80, 60));
    p.take_commands();

    // Press inside subsurface key(10) at content (70, 60) -> local (20, 20).
    p.handle_message(input(SurfaceInput::PointerButton {
        button: MouseButton::Left,
        pressed: true,
        x: 70.0,
        y: 60.0,
        mods: Modifiers::default(),
    }));
    let cmds = p.take_commands();
    assert!(cmds
        .iter()
        .any(|c| matches!(c, WaylandCommand::PointerEnter { surface, .. } if *surface == key(10))));

    // Drag outside subsurface onto toplevel (200, 200): MUST stay grabbed on key(10) with
    // local coords (150, 160), no PointerLeave/PointerEnter to key(3) mid-drag!
    p.handle_message(input(SurfaceInput::PointerMotion {
        x: 200.0,
        y: 200.0,
        mods: Modifiers::default(),
    }));
    let drag_cmds = p.take_commands();
    assert!(
        !drag_cmds
            .iter()
            .any(|c| matches!(c, WaylandCommand::PointerLeave { .. })),
        "drag across subsurface edge must not send Leave mid-press: {drag_cmds:?}"
    );
    assert!(
        drag_cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::PointerMotion { surface, x, y, .. }
                if *surface == key(10) && (*x - 150.0).abs() < 1e-3 && (*y - 160.0).abs() < 1e-3
        )),
        "drag motion must stay on grabbed subsurface: {drag_cmds:?}"
    );

    // Release at (200, 200): button release goes to key(10), THEN hover transitions to key(3).
    p.handle_message(input(SurfaceInput::PointerButton {
        button: MouseButton::Left,
        pressed: false,
        x: 200.0,
        y: 200.0,
        mods: Modifiers::default(),
    }));
    let rel_cmds = p.take_commands();
    assert!(rel_cmds.iter().any(|c| matches!(
        c,
        WaylandCommand::PointerButton { surface, pressed: false, .. } if *surface == key(10)
    )));
    assert!(rel_cmds.iter().any(|c| matches!(
        c,
        WaylandCommand::PointerLeave { surface } if *surface == key(10)
    )));
    assert!(rel_cmds.iter().any(|c| matches!(
        c,
        WaylandCommand::PointerEnter { surface, .. } if *surface == key(3)
    )));

    // Move back onto subsurface key(10), then remove it from the tree: must emit PointerLeave(key(10)).
    p.handle_message(input(SurfaceInput::PointerMotion {
        x: 70.0,
        y: 60.0,
        mods: Modifiers::default(),
    }));
    p.take_commands();
    p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
        parent: key(3),
        stack: vec![None],
    });
    let rm_cmds = p.take_commands();
    assert!(
        rm_cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::PointerLeave { surface } if *surface == key(10)
        )),
        "removing hovered subsurface must send PointerLeave: {rm_cmds:?}"
    );
}

#[test]
fn popup_window_geometry_updates_popup_overlay_rects_and_hit_bounds() {
    let mut p = provider();
    present_shm(&mut p, shm(400, 300));
    p.handle_wayland_event(WaylandEvent::PopupNew {
        surface: key(11),
        parent: key(3),
        x: 20,
        y: 20,
        width: 100,
        height: 100,
        grab: false,
    });
    present_child(&mut p, 11, shm(160, 120));
    // Resize logical geometry of popup to 150x110 (larger than initial positioner 100x100).
    p.handle_wayland_event(WaylandEvent::WindowGeometry {
        surface: key(11),
        x: 0,
        y: 0,
        width: 150,
        height: 110,
    });
    let rects = p.popup_overlay_rects();
    assert_eq!(rects.len(), 1);
    assert_eq!((rects[0].width, rects[0].height), (150.0, 110.0));
    // Point at (140, 80) is outside initial 100x100 but inside updated 150x110 geometry.
    assert_eq!(p.pointer_target_at(140.0, 80.0), (key(11), 120.0, 60.0));
}

#[test]
fn wayland_manager_tracks_and_clears_client_pids() {
    let mut mgr = WaylandManager::disabled();
    let client = ClientId(7);
    assert_eq!(mgr.client_pid(client), None);

    let route = mgr.route(WaylandEvent::ClientConnected {
        client,
        pid: Some(4242),
    });
    assert!(matches!(
        route,
        WaylandRoute::ClientConnected {
            client: ClientId(7),
            pid: Some(4242)
        }
    ));
    assert_eq!(mgr.client_pid(client), Some(4242));

    let _ = mgr.route(WaylandEvent::ClientDisconnected { client });
    assert_eq!(mgr.client_pid(client), None);
}
