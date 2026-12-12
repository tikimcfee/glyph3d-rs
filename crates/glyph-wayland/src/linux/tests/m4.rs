//! Milestone 4 over the real socket: `wp_viewport` source/destination and committed input
//! regions forwarded on `wl_shm` and DMA-BUF frames (and as `SurfaceState` on buffer-less
//! commits), `xdg_toplevel` window-management requests as `ToplevelRequest`, and
//! `SetOutputScale` reaching `wp_fractional_scale_v1`.
use super::client::*;
use super::host::{start, wait_for, Dir};
use super::m3::{keyed, start_dmabuf, Session, H, W};
use crate::linux::proto::*;
use crate::linux::wire::*;
use crate::{
    DmabufFrame, InputRegionOp, ShmFrame, SurfaceKey, ToplevelAction, WaylandCommand, WaylandEvent,
    WaylandHost,
};
use std::sync::mpsc::Receiver;

/// 24.8 fixed point.
fn fixed(v: f64) -> Value {
    Value::Fixed((v * 256.0).round() as i32)
}

/// Binds global `name` at `version` through a fresh registry.
fn bind(s: &mut Session, name: &str, version: u32) -> u32 {
    let reg = s.c.create(
        1,
        wl_display::REQ_GET_REGISTRY,
        &wl_registry::INTERFACE,
        vec![],
    );
    let globals = s.sync();
    let g = globals
        .iter()
        .find(|e| e.id == reg && e.name == "global" && e.args[1].as_str() == name)
        .unwrap_or_else(|| panic!("{name} advertised"));
    let id = s.c.alloc(find_iface(name));
    s.c.req(
        reg,
        wl_registry::REQ_BIND,
        vec![
            Value::Uint(g.args[0].as_uint()),
            Value::NewIdDyn {
                interface: name.into(),
                version,
                id,
            },
        ],
    );
    id
}

/// A configured toplevel: `(wl_surface, xdg_toplevel)`.
fn toplevel(s: &mut Session) -> (u32, u32) {
    let surf = s.surface();
    let x = s.c.create(
        s.wm,
        xdg_wm_base::REQ_GET_XDG_SURFACE,
        &xdg_surface::INTERFACE,
        vec![Value::Object(surf)],
    );
    let t = s.c.create(
        x,
        xdg_surface::REQ_GET_TOPLEVEL,
        &xdg_toplevel::INTERFACE,
        vec![],
    );
    s.c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    s.ack(x);
    (surf, t)
}

fn viewport(s: &mut Session, surf: u32) -> u32 {
    let vpr = bind(s, "wp_viewporter", 1);
    s.c.create(
        vpr,
        wp_viewporter::REQ_GET_VIEWPORT,
        &wp_viewport::INTERFACE,
        vec![Value::Object(surf)],
    )
}

fn set_viewport(s: &mut Session, vp: u32, src: (f64, f64, f64, f64), dst: (i32, i32)) {
    s.c.req(
        vp,
        wp_viewport::REQ_SET_SOURCE,
        vec![fixed(src.0), fixed(src.1), fixed(src.2), fixed(src.3)],
    );
    s.c.req(
        vp,
        wp_viewport::REQ_SET_DESTINATION,
        vec![Value::Int(dst.0), Value::Int(dst.1)],
    );
}

/// `ops` as a fresh `wl_region` (`true` adds, `false` subtracts).
fn region(s: &mut Session, ops: &[(i32, i32, i32, i32, bool)]) -> u32 {
    let r = s.c.create(
        s.comp,
        wl_compositor::REQ_CREATE_REGION,
        &wl_region::INTERFACE,
        vec![],
    );
    for &(x, y, w, h, add) in ops {
        let op = if add {
            wl_region::REQ_ADD
        } else {
            wl_region::REQ_SUBTRACT
        };
        s.c.req(
            r,
            op,
            vec![Value::Int(x), Value::Int(y), Value::Int(w), Value::Int(h)],
        );
    }
    r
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

fn shm_frame(host: &WaylandHost, woke: &Receiver<()>) -> (SurfaceKey, ShmFrame) {
    let evs = wait_for(host, woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitShm { .. }))
    });
    evs.into_iter()
        .find_map(|e| match e {
            WaylandEvent::CommitShm { surface, frame } => Some((surface, frame)),
            _ => None,
        })
        .unwrap()
}

fn dmabuf_frame(host: &WaylandHost, woke: &Receiver<()>) -> (SurfaceKey, DmabufFrame) {
    let evs = wait_for(host, woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitDmabuf { .. }))
    });
    evs.into_iter()
        .find_map(|e| match e {
            WaylandEvent::CommitDmabuf { surface, frame } => Some((surface, frame)),
            _ => None,
        })
        .unwrap()
}

#[test]
fn viewport_and_input_region_ride_shm_frames_and_buffer_less_commits() {
    let dir = Dir::new("m4-vp-shm");
    let (host, woke) = start(&dir, "wl-m4-vp-shm");
    let mut s = Session::new(&host);
    let (surf, _) = toplevel(&mut s);

    // A plain buffer: buffer-sized logical extent, no crop, infinite input region.
    let buf = s.shm_buffer(64, 48);
    s.attach_commit(surf, buf);
    let (top, f) = shm_frame(&host, &woke);
    assert_eq!((f.width, f.height), (64, 48));
    assert_eq!(f.logical_size, Some((64, 48)));
    assert_eq!(f.src_crop, None);
    assert_eq!(f.input_region, None);

    // Crop a 32x24 corner at (16, 8) and show it at 128x96; an input region with a hole.
    let vp = viewport(&mut s, surf);
    set_viewport(&mut s, vp, (16.0, 8.5, 32.0, 24.0), (128, 96));
    let r = region(&mut s, &[(0, 0, 128, 96, true), (10, 10, 20, 20, false)]);
    s.c.req(
        surf,
        wl_surface::REQ_SET_INPUT_REGION,
        vec![Value::Object(r)],
    );
    // The region is copied at set time: destroying it before the commit changes nothing.
    s.c.req(r, wl_region::REQ_DESTROY, vec![]);
    let buf2 = s.shm_buffer(64, 48);
    s.attach_commit(surf, buf2);
    let (k, f) = shm_frame(&host, &woke);
    assert_eq!(k, top);
    assert_eq!(f.logical_size, Some((128, 96)));
    assert_eq!(f.src_crop, Some((16.0, 8.5, 32.0, 24.0)));
    assert_eq!(
        f.input_region,
        Some(vec![op(0, 0, 128, 96, true), op(10, 10, 20, 20, false)])
    );

    // An empty region (click-through) committed without a new buffer: SurfaceState.
    let empty = region(&mut s, &[]);
    s.c.req(
        surf,
        wl_surface::REQ_SET_INPUT_REGION,
        vec![Value::Object(empty)],
    );
    s.c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::SurfaceState { .. }))
    });
    let state = evs
        .iter()
        .find_map(|e| match e {
            WaylandEvent::SurfaceState {
                surface,
                logical_size,
                src_crop,
                input_region,
            } => Some((*surface, *logical_size, *src_crop, input_region.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        state,
        (
            top,
            Some((128, 96)),
            Some((16.0, 8.5, 32.0, 24.0)),
            Some(vec![])
        )
    );

    // An unchanged buffer-less commit sends nothing; a null region resets to infinite, and the
    // retained state rides the next frame.
    s.c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    s.c.req(
        surf,
        wl_surface::REQ_SET_INPUT_REGION,
        vec![Value::Object(0)],
    );
    let buf3 = s.shm_buffer(64, 48);
    s.attach_commit(surf, buf3);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitShm { .. }))
    });
    assert!(
        !evs.iter()
            .any(|e| matches!(e, WaylandEvent::SurfaceState { .. })),
        "{evs:?}"
    );
    let f = evs
        .into_iter()
        .find_map(|e| match e {
            WaylandEvent::CommitShm { frame, .. } => Some(frame),
            _ => None,
        })
        .unwrap();
    assert_eq!(f.logical_size, Some((128, 96)));
    assert_eq!(f.src_crop, Some((16.0, 8.5, 32.0, 24.0)));
    assert_eq!(f.input_region, None);
}

#[test]
fn viewport_and_input_region_ride_dmabuf_frames() {
    let dir = Dir::new("m4-vp-dmabuf");
    let (host, woke) = start_dmabuf(&dir, "wl-m4-vp-dmabuf");
    let mut s = Session::new(&host);
    let (surf, _) = toplevel(&mut s);
    let vp = viewport(&mut s, surf);
    set_viewport(&mut s, vp, (4.0, 2.0, 8.0, 12.0), (200, 300));
    let r = region(&mut s, &[(0, 0, 50, 60, true)]);
    s.c.req(
        surf,
        wl_surface::REQ_SET_INPUT_REGION,
        vec![Value::Object(r)],
    );
    let buf = s.dmabuf_buffer(0x11);
    s.attach_commit(surf, buf);
    let (k, f) = dmabuf_frame(&host, &woke);
    assert_eq!((f.width, f.height), (W as u32, H as u32));
    assert_eq!(f.logical_size, Some((200, 300)));
    assert_eq!(f.src_crop, Some((4.0, 2.0, 8.0, 12.0)));
    assert_eq!(f.input_region, Some(vec![op(0, 0, 50, 60, true)]));
    host.send(WaylandCommand::BufferDone {
        surface: k,
        buffer_id: f.buffer_id,
        commit_id: f.commit_id,
    });

    // A buffer scale without a viewport: logical = buffer / scale, no crop.
    s.c.req(vp, wp_viewport::REQ_DESTROY, vec![]);
    s.c.req(surf, wl_surface::REQ_SET_BUFFER_SCALE, vec![Value::Int(2)]);
    let buf2 = s.dmabuf_buffer(0x22);
    s.attach_commit(surf, buf2);
    let (_, f) = dmabuf_frame(&host, &woke);
    assert_eq!(f.logical_size, Some((W as u32 / 2, H as u32 / 2)));
    assert_eq!(f.src_crop, None);
    assert_eq!(f.input_region, Some(vec![op(0, 0, 50, 60, true)]));
}

#[test]
fn xdg_toplevel_requests_become_toplevel_request_events() {
    let dir = Dir::new("m4-requests");
    let (host, woke) = start(&dir, "wl-m4-requests");
    let mut s = Session::new(&host);
    let surf = s.surface();
    let x = s.c.create(
        s.wm,
        xdg_wm_base::REQ_GET_XDG_SURFACE,
        &xdg_surface::INTERFACE,
        vec![Value::Object(surf)],
    );
    let t = s.c.create(
        x,
        xdg_surface::REQ_GET_TOPLEVEL,
        &xdg_toplevel::INTERFACE,
        vec![],
    );
    // Before the first commit (which announces the toplevel): window-state requests wait for
    // ToplevelNew, interactive ones (no mapped window to move) are dropped, and a later request
    // of a kind replaces an earlier one.
    s.c.req(t, xdg_toplevel::REQ_SET_FULLSCREEN, vec![Value::Object(0)]);
    s.c.req(t, xdg_toplevel::REQ_SET_MAXIMIZED, vec![]);
    s.c.req(t, xdg_toplevel::REQ_UNSET_MAXIMIZED, vec![]);
    s.c.req(
        t,
        xdg_toplevel::REQ_MOVE,
        vec![Value::Object(s.seat), Value::Uint(1)],
    );
    s.c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    s.ack(x);
    let buf = s.shm_buffer(32, 32);
    s.attach_commit(surf, buf);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitShm { .. }))
    });
    let top = keyed(&evs, |e| match e {
        WaylandEvent::ToplevelNew { surface, .. } => Some(*surface),
        _ => None,
    });
    let early: Vec<ToplevelAction> = evs
        .iter()
        .filter_map(|e| match e {
            WaylandEvent::ToplevelRequest { surface, action } if *surface == top => Some(*action),
            _ => None,
        })
        .collect();
    assert_eq!(
        early,
        [
            ToplevelAction::Fullscreen(true),
            ToplevelAction::Maximize(false)
        ]
    );

    let seat = s.seat;
    let ptr = s.c.create(
        seat,
        wl_seat::REQ_GET_POINTER,
        &wl_pointer::INTERFACE,
        vec![],
    );
    let _ = s.sync();

    // Spoofed/unfocused move & resize serials MUST be ignored by the compositor.
    s.c.req(
        t,
        xdg_toplevel::REQ_MOVE,
        vec![Value::Object(seat), Value::Uint(7)],
    );
    s.c.req(
        t,
        xdg_toplevel::REQ_RESIZE,
        vec![Value::Object(seat), Value::Uint(7), Value::Uint(10)],
    );

    // Deliver a real pointer press on `top` and read its serial from `wl_pointer.button`.
    host.send(WaylandCommand::PointerEnter {
        surface: top,
        x: 10.0,
        y: 10.0,
    });
    host.send(WaylandCommand::PointerButton {
        surface: top,
        linux_button: 0x110,
        pressed: true,
        time_ms: 42,
    });
    let ptr_evs = s.until(|e| e.id == ptr && e.name == "button");
    let press_serial = ptr_evs
        .iter()
        .find(|e| e.id == ptr && e.name == "button")
        .unwrap()
        .args[0]
        .as_uint();

    // Valid serial during active press on focused surface is accepted.
    s.c.req(
        t,
        xdg_toplevel::REQ_MOVE,
        vec![Value::Object(seat), Value::Uint(press_serial)],
    );
    s.c.req(
        t,
        xdg_toplevel::REQ_RESIZE,
        vec![
            Value::Object(seat),
            Value::Uint(press_serial),
            Value::Uint(10),
        ],
    );
    s.c.req(t, xdg_toplevel::REQ_SET_MAXIMIZED, vec![]);
    s.c.req(t, xdg_toplevel::REQ_UNSET_MAXIMIZED, vec![]);
    s.c.req(t, xdg_toplevel::REQ_SET_FULLSCREEN, vec![Value::Object(0)]);
    s.c.req(t, xdg_toplevel::REQ_UNSET_FULLSCREEN, vec![]);
    s.c.req(t, xdg_toplevel::REQ_SET_MINIMIZED, vec![]);
    s.c.req(
        t,
        xdg_toplevel::REQ_SHOW_WINDOW_MENU,
        vec![
            Value::Object(seat),
            Value::Uint(press_serial),
            Value::Int(5),
            Value::Int(-6),
        ],
    );
    let want = [
        ToplevelAction::Move,
        ToplevelAction::Resize { edges: 10 },
        ToplevelAction::Maximize(true),
        ToplevelAction::Maximize(false),
        ToplevelAction::Fullscreen(true),
        ToplevelAction::Fullscreen(false),
        ToplevelAction::Minimize,
        ToplevelAction::WindowMenu { x: 5, y: -6 },
    ];
    let actions = |e: &[WaylandEvent]| -> Vec<ToplevelAction> {
        e.iter()
            .filter_map(|e| match e {
                WaylandEvent::ToplevelRequest { surface, action } if *surface == top => {
                    Some(*action)
                }
                _ => None,
            })
            .collect()
    };
    let evs = wait_for(&host, &woke, |e| actions(e).len() >= want.len());
    assert_eq!(actions(&evs), want);
}

#[test]
fn set_output_scale_reaches_fractional_scale_objects_and_wl_output() {
    let dir = Dir::new("m4-scale");
    let (host, _woke) = start(&dir, "wl-m4-scale");
    let mut s = Session::new(&host);
    let surf = s.surface();
    let mgr = bind(&mut s, "wp_fractional_scale_manager_v1", 1);
    let output = bind(&mut s, "wl_output", 4);
    let frac = s.c.create(
        mgr,
        wp_fractional_scale_manager_v1::REQ_GET_FRACTIONAL_SCALE,
        &wp_fractional_scale_v1::INTERFACE,
        vec![Value::Object(surf)],
    );
    let evs = s.until(|e| e.id == frac && e.name == "preferred_scale");
    let first = evs
        .iter()
        .find(|e| e.id == frac && e.name == "preferred_scale")
        .unwrap();
    assert_eq!(first.args[0].as_uint(), 120);

    host.send(WaylandCommand::SetOutputScale { scale: 1.5 });
    let evs = s.until(|e| e.id == output && e.name == "done");
    let scale_of = |evs: &[Ev]| {
        evs.iter()
            .filter(|e| e.id == frac && e.name == "preferred_scale")
            .map(|e| e.args[0].as_uint())
            .collect::<Vec<_>>()
    };
    assert_eq!(scale_of(&evs), [180]);
    let out_scale = evs
        .iter()
        .find(|e| e.id == output && e.name == "scale")
        .unwrap();
    assert_eq!(out_scale.args[0].as_int(), 2);
    assert!(evs
        .iter()
        .any(|e| e.id == surf && e.name == "preferred_buffer_scale" && e.args[0].as_int() == 2));

    // Same integer scale (1.25 rounds up to 2): only the fractional objects hear of it. Bad
    // values are ignored.
    host.send(WaylandCommand::SetOutputScale { scale: f64::NAN });
    host.send(WaylandCommand::SetOutputScale { scale: -1.0 });
    host.send(WaylandCommand::SetOutputScale { scale: 1.25 });
    let mut evs = s.until(|e| e.id == frac && e.name == "preferred_scale");
    assert_eq!(scale_of(&evs), [150]);
    evs.extend(s.sync());
    assert!(
        !evs.iter().any(|e| e.id == output || e.id == surf),
        "integer-scale events for an unchanged integer scale"
    );

    // A brand-new surface created while output scale is 2 must immediately receive
    // `wl_surface.enter(output)` and `preferred_buffer_scale(2)`.
    let late_surf = s.surface();
    let late_evs = s.sync();
    assert!(
        late_evs
            .iter()
            .any(|e| e.id == late_surf && e.name == "enter" && e.args[0].as_uint() == output),
        "new surface must receive wl_surface.enter(output)"
    );
    assert!(
        late_evs.iter().any(|e| e.id == late_surf
            && e.name == "preferred_buffer_scale"
            && e.args[0].as_int() == 2),
        "new surface must receive preferred_buffer_scale(2)"
    );
}

#[test]
fn viewport_set_source_scales_by_buffer_scale_into_buffer_pixels() {
    let dir = Dir::new("m4-vp-hidpi");
    let (host, woke) = start(&dir, "wl-m4-vp-hidpi");
    let mut s = Session::new(&host);
    let (surf, _) = toplevel(&mut s);
    let vp = viewport(&mut s, surf);

    // Buffer is 400x400 at buffer_scale=2 (logical 200x200). `set_source(10, 20, 100, 80)` is in
    // surface coordinates, so buffer-pixel `src_crop` MUST be scaled 2x -> (20, 40, 200, 160),
    // while logical_size stays (100, 80).
    s.c.req(surf, wl_surface::REQ_SET_BUFFER_SCALE, vec![Value::Int(2)]);
    s.c.req(
        vp,
        wp_viewport::REQ_SET_SOURCE,
        vec![fixed(10.0), fixed(20.0), fixed(100.0), fixed(80.0)],
    );
    let buf = s.shm_buffer(400, 400);
    s.attach_commit(surf, buf);
    let (_, frame) = shm_frame(&host, &woke);
    assert_eq!(frame.logical_size, Some((100, 80)));
    assert_eq!(frame.src_crop, Some((20.0, 40.0, 200.0, 160.0)));
}
