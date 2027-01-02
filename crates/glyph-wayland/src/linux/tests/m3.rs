//! Milestone 3 over the real socket: `zwp_linux_dmabuf_v1` v4 (feedback, `create_immed`, the
//! `BufferDone` -> `wl_buffer.release` lifecycle, swapchain anti-starvation, rejected params),
//! `xdg_popup` and `wl_subsurface` forwarding, `wp_cursor_shape_v1`, and the acquire-fence gate.
//!
//! A memfd stands in for a DMA-BUF: it has a length for the bounds check and no implicit fence.
use super::client::*;
use super::host::{wait_for, Dir};
use crate::linux::proto::*;
use crate::linux::sys;
use crate::linux::wire::*;
use crate::{DmabufConfig, SurfaceKey, WaylandCommand, WaylandConfig, WaylandEvent, WaylandHost};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

const XR24: u32 = u32::from_le_bytes(*b"XR24");
const AR24: u32 = u32::from_le_bytes(*b"AR24");
const AB24: u32 = u32::from_le_bytes(*b"AB24");
pub(super) const W: i32 = 16;
pub(super) const H: i32 = 16;

pub(super) fn memfd(len: usize, fill: u8) -> OwnedFd {
    // SAFETY: a NUL-terminated name literal and valid flags; the result is checked below.
    let fd = unsafe { sys::memfd_create(c"glyph-wl-m3".as_ptr(), sys::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: memfd_create returned a fresh fd that nothing else owns.
    let mut f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    f.write_all(&vec![fill; len]).unwrap();
    f.into()
}

pub(super) fn start_dmabuf(dir: &Dir, name: &str) -> (WaylandHost, Receiver<()>) {
    let (tx, rx) = channel();
    let config = WaylandConfig {
        socket_name: Some(name.into()),
        advertise_dmabuf: true,
        dmabuf: Some(DmabufConfig {
            main_device: 0xe280,
            formats: vec![(XR24, 0), (AR24, 0)],
            render_node: None,
        }),
        ..WaylandConfig::default()
    };
    let host = WaylandHost::start_in(
        &dir.0,
        config,
        Arc::new(move || {
            let _ = tx.send(());
        }),
    )
    .unwrap();
    assert!(host.dmabuf_enabled());
    assert!(!host.syncobj_enabled());
    (host, rx)
}

/// A connected client with the globals the tests use bound.
pub(super) struct Session {
    pub(super) c: Client,
    pub(super) comp: u32,
    pub(super) shm: u32,
    pub(super) wm: u32,
    pub(super) sub: u32,
    pub(super) seat: u32,
    pub(super) shape: u32,
    pub(super) dmabuf: Option<u32>,
}

impl Session {
    pub(super) fn new(host: &WaylandHost) -> Self {
        let mut c = Client::new(UnixStream::connect(host.socket_path()).unwrap());
        let reg = c.create(
            1,
            wl_display::REQ_GET_REGISTRY,
            &wl_registry::INTERFACE,
            vec![],
        );
        let globals = sync(&mut c);
        let mut bind = |name: &str, version: u32| -> Option<u32> {
            let g = globals
                .iter()
                .find(|e| e.name == "global" && e.args[1].as_str() == name)?;
            let id = c.alloc(find_iface(name));
            c.req(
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
            Some(id)
        };
        let comp = bind("wl_compositor", 6).unwrap();
        let shm = bind("wl_shm", 1).unwrap();
        let wm = bind("xdg_wm_base", 6).unwrap();
        let sub = bind("wl_subcompositor", 1).unwrap();
        let seat = bind("wl_seat", 8).unwrap();
        let shape = bind("wp_cursor_shape_manager_v1", 1).unwrap();
        let dmabuf = bind("zwp_linux_dmabuf_v1", 4);
        assert!(
            globals
                .iter()
                .all(|e| e.name != "global"
                    || e.args[1].as_str() != "wp_linux_drm_syncobj_manager_v1")
        );
        Self {
            c,
            comp,
            shm,
            wm,
            sub,
            seat,
            shape,
            dmabuf,
        }
    }

    pub(super) fn surface(&mut self) -> u32 {
        self.c.create(
            self.comp,
            wl_compositor::REQ_CREATE_SURFACE,
            &wl_surface::INTERFACE,
            vec![],
        )
    }

    /// A configured (acked, not yet mapped) toplevel: `(wl_surface, xdg_surface)`.
    pub(super) fn toplevel(&mut self) -> (u32, u32) {
        let s = self.surface();
        let x = self.c.create(
            self.wm,
            xdg_wm_base::REQ_GET_XDG_SURFACE,
            &xdg_surface::INTERFACE,
            vec![Value::Object(s)],
        );
        let _t = self.c.create(
            x,
            xdg_surface::REQ_GET_TOPLEVEL,
            &xdg_toplevel::INTERFACE,
            vec![],
        );
        self.c.req(s, wl_surface::REQ_COMMIT, vec![]);
        self.ack(x);
        (s, x)
    }

    /// Waits for `xdg`'s configure and acks it.
    pub(super) fn ack(&mut self, xdg: u32) {
        let serial = loop {
            if let Some(e) = self
                .c
                .wait()
                .into_iter()
                .find(|e| e.id == xdg && e.name == "configure")
            {
                break e.args[0].as_uint();
            }
        };
        self.c.req(
            xdg,
            xdg_surface::REQ_ACK_CONFIGURE,
            vec![Value::Uint(serial)],
        );
    }

    pub(super) fn shm_buffer(&mut self, w: i32, h: i32) -> u32 {
        let pool = self.c.create(
            self.shm,
            wl_shm::REQ_CREATE_POOL,
            &wl_shm_pool::INTERFACE,
            vec![
                Value::Fd(memfd((w * h * 4) as usize, 0x40)),
                Value::Int(w * h * 4),
            ],
        );
        self.c.create(
            pool,
            wl_shm_pool::REQ_CREATE_BUFFER,
            &wl_buffer::INTERFACE,
            vec![
                Value::Int(0),
                Value::Int(w),
                Value::Int(h),
                Value::Int(w * 4),
                Value::Uint(crate::linux::shm::XRGB8888),
            ],
        )
    }

    /// A `zwp_linux_buffer_params_v1` with `planes` planes of one `W`x`H` memfd each.
    pub(super) fn params(&mut self, planes: u32, stride: u32, fill: u8) -> u32 {
        let params = self.c.create(
            self.dmabuf.unwrap(),
            zwp_linux_dmabuf_v1::REQ_CREATE_PARAMS,
            &zwp_linux_buffer_params_v1::INTERFACE,
            vec![],
        );
        for idx in 0..planes {
            self.c.req(
                params,
                zwp_linux_buffer_params_v1::REQ_ADD,
                vec![
                    Value::Fd(memfd((W * H * 4) as usize, fill)),
                    Value::Uint(idx),
                    Value::Uint(0),
                    Value::Uint(stride),
                    Value::Uint(0),
                    Value::Uint(0),
                ],
            );
        }
        params
    }

    /// A `W`x`H` XRGB8888 DMA-BUF `wl_buffer` made with `create_immed`.
    pub(super) fn dmabuf_buffer(&mut self, fill: u8) -> u32 {
        let params = self.params(1, (W * 4) as u32, fill);
        self.c.create(
            params,
            zwp_linux_buffer_params_v1::REQ_CREATE_IMMED,
            &wl_buffer::INTERFACE,
            vec![
                Value::Int(W),
                Value::Int(H),
                Value::Uint(XR24),
                Value::Uint(0),
            ],
        )
    }

    pub(super) fn attach_commit(&mut self, surface: u32, buffer: u32) {
        self.c.req(
            surface,
            wl_surface::REQ_ATTACH,
            vec![Value::Object(buffer), Value::Int(0), Value::Int(0)],
        );
        self.c.req(surface, wl_surface::REQ_COMMIT, vec![]);
    }

    /// Blocks until the server answered a `wl_display.sync`; returns everything read meanwhile.
    pub(super) fn sync(&mut self) -> Vec<Ev> {
        sync(&mut self.c)
    }

    /// Reads until an event matching `f` arrives (bounded by the client's read timeout).
    pub(super) fn until(&mut self, f: impl Fn(&Ev) -> bool) -> Vec<Ev> {
        let mut all = Vec::new();
        while !all.iter().any(&f) {
            all.extend(self.c.wait());
        }
        all
    }
}

pub(super) fn sync(c: &mut Client) -> Vec<Ev> {
    let cb = c.create(1, wl_display::REQ_SYNC, &wl_callback::INTERFACE, vec![]);
    let mut evs = Vec::new();
    while !evs.iter().any(|e: &Ev| e.id == cb && e.name == "done") {
        evs.extend(c.wait());
    }
    evs
}

pub(super) fn keyed(
    evs: &[WaylandEvent],
    f: impl Fn(&WaylandEvent) -> Option<SurfaceKey>,
) -> SurfaceKey {
    evs.iter().find_map(f).expect("event present")
}

pub(super) fn released(evs: &[Ev], buffer: u32) -> bool {
    evs.iter().any(|e| e.id == buffer && e.name == "release")
}

#[test]
fn dmabuf_feedback_create_immed_commit_and_buffer_done_release() {
    let dir = Dir::new("m3-dmabuf");
    let (host, woke) = start_dmabuf(&dir, "wl-m3-dmabuf");
    let mut s = Session::new(&host);

    // v4 feedback: a 16-byte-per-entry table, the device, one tranche with both formats.
    let fb = s.c.create(
        s.dmabuf.unwrap(),
        zwp_linux_dmabuf_v1::REQ_GET_DEFAULT_FEEDBACK,
        &zwp_linux_dmabuf_feedback_v1::INTERFACE,
        vec![],
    );
    let evs = s.until(|e| e.id == fb && e.name == "done");
    let names: Vec<&str> = evs.iter().filter(|e| e.id == fb).map(|e| e.name).collect();
    assert_eq!(
        names,
        [
            "format_table",
            "main_device",
            "tranche_target_device",
            "tranche_flags",
            "tranche_formats",
            "tranche_done",
            "done"
        ]
    );
    let table = evs.iter().find(|e| e.name == "format_table").unwrap();
    assert_eq!(table.args[1].as_uint(), 32);
    let dev = evs.iter().find(|e| e.name == "main_device").unwrap();
    assert_eq!(dev.args[0].as_bytes(), 0xe280u64.to_ne_bytes());
    let formats = evs.iter().find(|e| e.name == "tranche_formats").unwrap();
    assert_eq!(formats.args[0].as_bytes(), [0, 0, 1, 0]);

    let (surf, _) = s.toplevel();
    let buf = s.dmabuf_buffer(0x5a);
    s.attach_commit(surf, buf);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitDmabuf { .. }))
    });
    let top = keyed(&evs, |e| match e {
        WaylandEvent::ToplevelNew { surface, .. } => Some(*surface),
        _ => None,
    });
    let frame = evs
        .into_iter()
        .find_map(|e| match e {
            WaylandEvent::CommitDmabuf { surface, frame } => Some((surface, frame)),
            _ => None,
        })
        .unwrap();
    assert_eq!(frame.0, top);
    let f = frame.1;
    assert_eq!(
        (
            f.buffer_id,
            f.width,
            f.height,
            f.drm_format,
            f.modifier,
            f.stride,
            f.offset
        ),
        (buf, 16, 16, XR24, 0, 64, 0)
    );
    assert!(!f.premultiplied, "XRGB8888 is opaque");
    assert!(f.acquire_fence.is_none(), "the server waits for the fence");
    // The host's fd is its own dup of the client's buffer.
    let mut byte = [0u8; 1];
    // SAFETY: `f.fd` is a live memfd and `byte` a live 1-byte buffer.
    let n = unsafe { libc_pread(f.fd.as_raw_fd(), &mut byte) };
    assert_eq!((n, byte[0]), (1, 0x5a));

    // Held until the host is done with it.
    assert!(!released(&s.sync(), buf), "released before BufferDone");
    host.send(WaylandCommand::BufferDone {
        surface: top,
        buffer_id: buf,
        commit_id: f.commit_id,
    });
    s.until(|e| e.id == buf && e.name == "release");
    // A second BufferDone for the same commit is ignored (no double release).
    host.send(WaylandCommand::BufferDone {
        surface: top,
        buffer_id: buf,
        commit_id: f.commit_id,
    });
    assert!(!released(&s.sync(), buf));
}

extern "C" {
    fn pread(fd: i32, buf: *mut std::ffi::c_void, count: usize, offset: i64) -> isize;
}
/// `pread` of `buf.len()` bytes at offset 0.
unsafe fn libc_pread(fd: i32, buf: &mut [u8]) -> isize {
    // SAFETY: the caller passes a live fd; `buf` is a live buffer of `buf.len()` bytes.
    unsafe { pread(fd, buf.as_mut_ptr().cast(), buf.len(), 0) }
}

#[test]
fn coalesced_dmabuf_frame_releases_the_superseded_buffer_at_once() {
    let dir = Dir::new("m3-coalesce");
    let (host, woke) = start_dmabuf(&dir, "wl-m3-coalesce");
    let mut s = Session::new(&host);
    let (surf, _) = s.toplevel();
    let (a, b, c) = (s.dmabuf_buffer(1), s.dmabuf_buffer(2), s.dmabuf_buffer(3));
    // Three commits the host never drains in between: a 3-buffer swapchain.
    s.attach_commit(surf, a);
    s.sync();
    s.attach_commit(surf, b);
    // A was superseded in the queue: it comes back without the host's help.
    s.until(|e| e.id == a && e.name == "release");
    s.attach_commit(surf, c);
    s.until(|e| e.id == b && e.name == "release");
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitDmabuf { .. }))
    });
    let frames: Vec<u32> = evs
        .iter()
        .filter_map(|e| match e {
            WaylandEvent::CommitDmabuf { frame, .. } => Some(frame.buffer_id),
            _ => None,
        })
        .collect();
    assert_eq!(frames, [c], "only the latest frame reaches the host");
    assert!(!released(&s.sync(), c), "the delivered frame stays held");

    // A frame orphaned by its toplevel's close is released too.
    let (surf2, _) = s.toplevel();
    let d = s.dmabuf_buffer(4);
    s.attach_commit(surf2, d);
    s.sync();
    s.c.req(surf2, wl_surface::REQ_DESTROY, vec![]);
    s.until(|e| e.id == d && e.name == "release");
}

#[test]
fn invalid_dmabuf_params_are_rejected_cleanly() {
    let dir = Dir::new("m3-reject");
    let (host, _woke) = start_dmabuf(&dir, "wl-m3-reject");
    let mut s = Session::new(&host);
    let create = |s: &mut Session, params: u32, w: i32, h: i32, fmt: u32| {
        s.c.req(
            params,
            zwp_linux_buffer_params_v1::REQ_CREATE,
            vec![
                Value::Int(w),
                Value::Int(h),
                Value::Uint(fmt),
                Value::Uint(0),
            ],
        );
    };
    // What the host cannot import is a soft `failed`; the client lives on.
    let two_planes = s.params(2, (W * 4) as u32, 0);
    create(&mut s, two_planes, W, H, XR24);
    let huge = s.params(1, (W * 4) as u32, 0);
    create(&mut s, huge, 9000, H, XR24);
    let evs = s.sync();
    let failed: Vec<u32> = evs
        .iter()
        .filter(|e| e.name == "failed")
        .map(|e| e.id)
        .collect();
    assert_eq!(failed, [two_planes, huge]);
    // A good one still works on the same connection.
    let ok = s.params(1, (W * 4) as u32, 0);
    create(&mut s, ok, W, H, XR24);
    assert!(s.sync().iter().any(|e| e.id == ok && e.name == "created"));

    // Protocol errors kill the client, not the server.
    for (planes, stride, w, fmt, code) in [
        (
            1,
            0,
            W,
            XR24,
            zwp_linux_buffer_params_v1::ERROR_INVALID_DIMENSIONS,
        ),
        (
            1,
            (W * 4) as u32,
            W,
            AB24,
            zwp_linux_buffer_params_v1::ERROR_INVALID_FORMAT,
        ),
        (
            1,
            (W * 4) as u32,
            0,
            XR24,
            zwp_linux_buffer_params_v1::ERROR_INVALID_DIMENSIONS,
        ),
        (
            2,
            (W * 4) as u32,
            W,
            XR24,
            zwp_linux_buffer_params_v1::ERROR_INVALID_WL_BUFFER,
        ),
    ] {
        let mut bad = Session::new(&host);
        let params = bad.params(planes, stride, 0);
        bad.c.create(
            params,
            zwp_linux_buffer_params_v1::REQ_CREATE_IMMED,
            &wl_buffer::INTERFACE,
            vec![
                Value::Int(w),
                Value::Int(H),
                Value::Uint(fmt),
                Value::Uint(0),
            ],
        );
        let evs = bad.until(|e| e.iface == "wl_display" && e.name == "error");
        let err = evs.iter().find(|e| e.name == "error").unwrap();
        assert_eq!(
            err.args[0].as_uint(),
            params,
            "{planes} {stride} {w} {fmt:#x}"
        );
        assert_eq!(
            err.args[1].as_uint(),
            code,
            "{planes} {stride} {w} {fmt:#x}"
        );
    }
    // The first client is untouched.
    s.sync();
}

#[test]
fn popup_new_commit_moved_and_dismissed() {
    let dir = Dir::new("m3-popup");
    let (host, woke) = start_dmabuf(&dir, "wl-m3-popup");
    let mut s = Session::new(&host);
    let (surf, xdg) = s.toplevel();
    let buf = s.shm_buffer(W, H);
    s.attach_commit(surf, buf);
    let positioner = |s: &mut Session, x: i32| {
        let p = s.c.create(
            s.wm,
            xdg_wm_base::REQ_CREATE_POSITIONER,
            &xdg_positioner::INTERFACE,
            vec![],
        );
        s.c.req(
            p,
            xdg_positioner::REQ_SET_SIZE,
            vec![Value::Int(40), Value::Int(20)],
        );
        s.c.req(
            p,
            xdg_positioner::REQ_SET_ANCHOR_RECT,
            vec![Value::Int(x), Value::Int(10), Value::Int(1), Value::Int(1)],
        );
        p
    };
    let pos = positioner(&mut s, 10);
    let psurf = s.surface();
    let pxdg = s.c.create(
        s.wm,
        xdg_wm_base::REQ_GET_XDG_SURFACE,
        &xdg_surface::INTERFACE,
        vec![Value::Object(psurf)],
    );
    let popup = s.c.create(
        pxdg,
        xdg_surface::REQ_GET_POPUP,
        &xdg_popup::INTERFACE,
        vec![Value::Object(xdg), Value::Object(pos)],
    );
    s.c.req(psurf, wl_surface::REQ_COMMIT, vec![]);
    s.ack(pxdg);
    let pbuf = s.shm_buffer(40, 20);
    s.attach_commit(psurf, pbuf);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitShm { frame, .. } if frame.width == 40))
    });
    let top = keyed(&evs, |e| match e {
        WaylandEvent::ToplevelNew { surface, .. } => Some(*surface),
        _ => None,
    });
    let new_at = evs
        .iter()
        .position(|e| matches!(e, WaylandEvent::PopupNew { .. }))
        .expect("PopupNew");
    let WaylandEvent::PopupNew {
        surface: pkey,
        parent,
        width,
        height,
        grab,
        ..
    } = evs[new_at]
    else {
        unreachable!()
    };
    assert_eq!((parent, width, height, grab), (top, 40, 20, false));
    assert_eq!(pkey.object_id, psurf);
    let commit_at = evs
        .iter()
        .position(|e| matches!(e, WaylandEvent::CommitShm { surface, .. } if *surface == pkey))
        .expect("popup frame keyed by the popup");
    assert!(
        new_at < commit_at,
        "PopupNew precedes the popup's first frame"
    );

    // Pointer input reaches the popup surface.
    let pointer = s.c.create(
        s.seat,
        wl_seat::REQ_GET_POINTER,
        &wl_pointer::INTERFACE,
        vec![],
    );
    s.sync();
    host.send(WaylandCommand::PointerMotion {
        surface: pkey,
        x: 3.0,
        y: 4.0,
        time_ms: 1,
    });
    s.until(|e| e.id == pointer && e.name == "enter" && e.args[1].as_uint() == psurf);

    // xdg_popup.reposition -> PopupMoved.
    let pos2 = positioner(&mut s, 30);
    s.c.req(
        popup,
        xdg_popup::REQ_REPOSITION,
        vec![Value::Object(pos2), Value::Uint(7)],
    );
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::PopupMoved { .. }))
    });
    assert!(evs.iter().any(|e| matches!(
        e,
        WaylandEvent::PopupMoved { surface, width: 40, height: 20, .. } if *surface == pkey
    )));

    // DismissPopup -> popup_done to the client, PopupClosed to the host.
    host.send(WaylandCommand::DismissPopup { surface: pkey });
    s.until(|e| e.id == popup && e.name == "popup_done");
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::PopupClosed { .. }))
    });
    assert!(evs
        .iter()
        .any(|e| matches!(e, WaylandEvent::PopupClosed { surface } if *surface == pkey)));
    // The client's own teardown afterwards closes nothing twice.
    s.c.req(popup, xdg_popup::REQ_DESTROY, vec![]);
    s.c.req(psurf, wl_surface::REQ_DESTROY, vec![]);
    s.sync();
    let after = host.drain_events();
    assert!(
        !after
            .iter()
            .any(|e| matches!(e, WaylandEvent::PopupClosed { .. })),
        "{after:?}"
    );
}

#[test]
fn subsurface_tree_precedes_its_forwarded_frames() {
    let dir = Dir::new("m3-sub");
    let (host, woke) = start_dmabuf(&dir, "wl-m3-sub");
    let mut s = Session::new(&host);
    let (surf, _) = s.toplevel();
    let buf = s.shm_buffer(W, H);
    s.attach_commit(surf, buf);
    let child = s.surface();
    let _sub = s.c.create(
        s.sub,
        wl_subcompositor::REQ_GET_SUBSURFACE,
        &wl_subsurface::INTERFACE,
        vec![Value::Object(child), Value::Object(surf)],
    );
    s.c.req(
        _sub,
        wl_subsurface::REQ_SET_POSITION,
        vec![Value::Int(5), Value::Int(7)],
    );
    // A DMA-BUF on the (synchronized) child, applied with the parent's next commit.
    let cbuf = s.dmabuf_buffer(9);
    s.attach_commit(child, cbuf);
    s.c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitDmabuf { .. }))
    });
    let top = keyed(&evs, |e| match e {
        WaylandEvent::ToplevelNew { surface, .. } => Some(*surface),
        _ => None,
    });
    let ckey = SurfaceKey {
        client: top.client,
        object_id: child,
    };
    let tree_at = evs
        .iter()
        .position(|e| {
            matches!(e, WaylandEvent::SubsurfaceTree { parent, stack }
                if *parent == top && stack == &vec![None, Some((ckey, (5, 7)))])
        })
        .expect("SubsurfaceTree");
    let frame_at = evs
        .iter()
        .position(|e| matches!(e, WaylandEvent::CommitDmabuf { surface, frame } if *surface == ckey && frame.buffer_id == cbuf))
        .expect("child frame keyed by the child");
    assert!(tree_at < frame_at);
    let commit_id = match &evs[frame_at] {
        WaylandEvent::CommitDmabuf { frame, .. } => frame.commit_id,
        _ => unreachable!(),
    };
    host.send(WaylandCommand::BufferDone {
        surface: ckey,
        buffer_id: cbuf,
        commit_id,
    });
    s.until(|e| e.id == cbuf && e.name == "release");
}

#[test]
fn cursor_shape_is_forwarded() {
    let dir = Dir::new("m3-cursor");
    let (host, woke) = start_dmabuf(&dir, "wl-m3-cursor");
    let mut s = Session::new(&host);
    let (surf, _) = s.toplevel();
    let buf = s.shm_buffer(W, H);
    s.attach_commit(surf, buf);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::ToplevelNew { .. }))
    });
    let top = keyed(&evs, |e| match e {
        WaylandEvent::ToplevelNew { surface, .. } => Some(*surface),
        _ => None,
    });
    let pointer = s.c.create(
        s.seat,
        wl_seat::REQ_GET_POINTER,
        &wl_pointer::INTERFACE,
        vec![],
    );
    let device = s.c.create(
        s.shape,
        wp_cursor_shape_manager_v1::REQ_GET_POINTER,
        &wp_cursor_shape_device_v1::INTERFACE,
        vec![Value::Object(pointer)],
    );
    s.sync();
    host.send(WaylandCommand::PointerEnter {
        surface: top,
        x: 1.0,
        y: 1.0,
    });
    let evs = s.until(|e| e.id == pointer && e.name == "enter");
    let serial = evs
        .iter()
        .find(|e| e.id == pointer && e.name == "enter")
        .unwrap()
        .args[0]
        .as_uint();
    s.c.req(
        device,
        wp_cursor_shape_device_v1::REQ_SET_SHAPE,
        vec![Value::Uint(serial), Value::Uint(9)],
    );
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CursorShape { .. }))
    });
    assert!(evs.iter().any(
        |e| matches!(e, WaylandEvent::CursorShape { client, shape: 9 } if *client == top.client)
    ));
}

/// The acquire-fence gate on the compositor itself: a commit whose fence (an eventfd here) has
/// not signalled holds its client's later events, lets other clients' events pass, and names the
/// fd to wait on; signalling it releases everything in order.
#[test]
fn unsignalled_acquire_fence_holds_only_its_clients_events() {
    use crate::linux::compositor::dmabuf::{DmabufBuffer, DmabufCommit};
    use crate::linux::compositor::{BufferUpdate, Compositor, OutputInfo, UiEvent};
    use crate::linux::server::Server;
    let mut srv = Server::new().unwrap();
    let mut comp = Compositor::new(&mut srv.core, OutputInfo::default(), &crate::xkb::US).unwrap();
    // SAFETY: plain syscall with valid flags; the result is checked below.
    let efd = unsafe { sys::eventfd(0, sys::EFD_CLOEXEC | sys::EFD_NONBLOCK) };
    assert!(efd >= 0);
    // SAFETY: eventfd returned a fresh fd that nothing else owns.
    let fence = unsafe { OwnedFd::from_raw_fd(efd) };
    let raw = fence.as_raw_fd();
    let data = Arc::new(DmabufBuffer {
        width: 4,
        height: 4,
        fourcc: XR24,
        modifier: 0,
        fd: memfd(64, 0),
        offset: 0,
        stride: 16,
    });
    let commit = |surface, buffer| UiEvent::Commit {
        surface,
        root_surface: surface,
        serial: 1,
        buffer,
        has_frame_callbacks: false,
        scale: 1,
        transform: 0,
        input_region: None,
        size: (4, 4),
        src: None,
    };
    comp.events.push(commit(
        (1, 10),
        BufferUpdate::Dmabuf(DmabufCommit {
            buffer: 20,
            commit_id: 1,
            data,
            acquire: Some(fence),
            point: None,
            since: std::time::Instant::now(),
            damage: Vec::new(),
        }),
    ));
    comp.events.push(UiEvent::Mapped { surface: (1, 10) });
    comp.events.push(UiEvent::Mapped { surface: (2, 30) });
    let ready = comp.take_events();
    assert!(
        matches!(ready.as_slice(), [UiEvent::Mapped { surface: (2, 30) }]),
        "{ready:?}"
    );
    assert_eq!(comp.gates().len(), 1);
    assert_eq!(comp.gates()[0].fd, Some(raw));
    assert_eq!(comp.blocked_clients(), &[1]);
    // Still unsignalled: nothing moves.
    assert!(comp.take_events().is_empty());
    let one = 1u64;
    // SAFETY: `raw` is the live eventfd held by the queued commit; `one` is a live 8-byte value.
    let wrote = unsafe { sys::write(raw, (&one as *const u64).cast(), 8) };
    assert_eq!(wrote, 8);
    let ready = comp.take_events();
    assert!(
        matches!(
            ready.as_slice(),
            [
                UiEvent::Commit {
                    buffer: BufferUpdate::Dmabuf(DmabufCommit { acquire: None, .. }),
                    ..
                },
                UiEvent::Mapped { surface: (1, 10) }
            ]
        ),
        "{ready:?}"
    );
    assert!(comp.gates().is_empty());
    assert!(comp.blocked_clients().is_empty());
}

extern "C" {
    fn ftruncate(fd: i32, length: i64) -> i32;
}

#[test]
fn dmabuf_format_table_memfd_is_sealed_immutable() {
    let dir = Dir::new("m3-sealed-table");
    let (host, _woke) = start_dmabuf(&dir, "wl-m3-sealed");
    let mut s = Session::new(&host);
    let fb = s.c.create(
        s.dmabuf.unwrap(),
        zwp_linux_dmabuf_v1::REQ_GET_DEFAULT_FEEDBACK,
        &zwp_linux_dmabuf_feedback_v1::INTERFACE,
        vec![],
    );
    let evs = s.until(|e| e.id == fb && e.name == "done");
    let table_ev = evs
        .into_iter()
        .find(|e| e.id == fb && e.name == "format_table")
        .expect("format_table event");
    let Value::Fd(table_fd) = &table_ev.args[0] else {
        panic!("expected fd in format_table");
    };
    // SAFETY: `table_fd` is a live owned fd; ftruncate and write on a sealed memfd must fail with EPERM.
    let trunc_rc = unsafe { ftruncate(table_fd.as_raw_fd(), 0) };
    assert_eq!(trunc_rc, -1, "sealed format table must reject ftruncate");
    let byte = [0xffu8; 1];
    // SAFETY: `table_fd` is live and `byte` is a live 1-byte buffer.
    let write_rc = unsafe { sys::write(table_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
    assert_eq!(write_rc, -1, "sealed format table must reject write");
    // And a second client still reads the intact 32-byte table.
    let mut bytes = [0u8; 4];
    // SAFETY: `table_fd` is live and `bytes` is a live 4-byte buffer.
    let n = unsafe { libc_pread(table_fd.as_raw_fd(), &mut bytes) };
    assert_eq!((n, u32::from_ne_bytes(bytes)), (4, XR24));
}

#[test]
fn sync_subsurface_double_commit_releases_superseded_buffer() {
    let dir = Dir::new("m3-sync-sub");
    let (host, woke) = start_dmabuf(&dir, "wl-m3-sync-sub");
    let mut s = Session::new(&host);
    let (surf, _) = s.toplevel();
    let buf = s.shm_buffer(W, H);
    s.attach_commit(surf, buf);
    let child = s.surface();
    let _sub = s.c.create(
        s.sub,
        wl_subcompositor::REQ_GET_SUBSURFACE,
        &wl_subsurface::INTERFACE,
        vec![Value::Object(child), Value::Object(surf)],
    );
    // Two commits on the synchronized subsurface before the parent commits: first buffer must be
    // released immediately instead of leaking forever.
    let a = s.dmabuf_buffer(0x11);
    let b = s.dmabuf_buffer(0x22);
    s.attach_commit(child, a);
    s.attach_commit(child, b);
    s.until(|e| e.id == a && e.name == "release");
    // Now parent commits -> only `b` arrives at the host.
    s.c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitDmabuf { frame, .. } if frame.buffer_id == b))
    });
    let (ckey, commit_id) = evs
        .iter()
        .find_map(|e| match e {
            WaylandEvent::CommitDmabuf { surface, frame } if frame.buffer_id == b => {
                Some((*surface, frame.commit_id))
            }
            _ => None,
        })
        .expect("second subsurface dmabuf reached host");
    host.send(WaylandCommand::BufferDone {
        surface: ckey,
        buffer_id: b,
        commit_id,
    });
    s.until(|e| e.id == b && e.name == "release");
}

#[test]
fn sync_subsurface_reattach_same_buffer_does_not_release_early() {
    let dir = Dir::new("m3-sync-same");
    let (host, woke) = start_dmabuf(&dir, "wl-m3-sync-same");
    let mut s = Session::new(&host);
    let (surf, _) = s.toplevel();
    let buf = s.shm_buffer(W, H);
    s.attach_commit(surf, buf);
    let child = s.surface();
    let _sub = s.c.create(
        s.sub,
        wl_subcompositor::REQ_GET_SUBSURFACE,
        &wl_subsurface::INTERFACE,
        vec![Value::Object(child), Value::Object(surf)],
    );
    // Re-attaching the exact same buffer before parent commit must NOT release it early!
    let a = s.dmabuf_buffer(0x33);
    s.attach_commit(child, a);
    s.attach_commit(child, a);
    assert!(
        !released(&s.sync(), a),
        "re-attaching the same cached buffer must not emit wl_buffer.release early"
    );
    // Parent commit delivers `a` to the host; release arrives only after host BufferDone.
    s.c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitDmabuf { frame, .. } if frame.buffer_id == a))
    });
    let (ckey, commit_id) = evs
        .iter()
        .find_map(|e| match e {
            WaylandEvent::CommitDmabuf { surface, frame } if frame.buffer_id == a => {
                Some((*surface, frame.commit_id))
            }
            _ => None,
        })
        .expect("subsurface dmabuf reached host");
    assert!(
        !released(&s.sync(), a),
        "buffer stays held until host BufferDone"
    );
    host.send(WaylandCommand::BufferDone {
        surface: ckey,
        buffer_id: a,
        commit_id,
    });
    s.until(|e| e.id == a && e.name == "release");
}

#[test]
fn wl_buffer_id_reuse_across_surfaces_never_aliases_release() {
    let dir = Dir::new("m3-id-reuse");
    let (host, woke) = start_dmabuf(&dir, "wl-m3-reuse");
    let mut s = Session::new(&host);
    let (surf1, _) = s.toplevel();
    let (surf2, _) = s.toplevel();
    let b1 = s.dmabuf_buffer(0xaa);
    s.attach_commit(surf1, b1);
    let evs1 = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitDmabuf { frame, .. } if frame.buffer_id == b1))
    });
    let (k1, cid1) = evs1
        .iter()
        .find_map(|e| match e {
            WaylandEvent::CommitDmabuf { surface, frame } if frame.buffer_id == b1 => {
                Some((*surface, frame.commit_id))
            }
            _ => None,
        })
        .expect("commit 1");
    // Destroy b1 while commit 1 is still displayed on surf1, then force-reuse the EXACT same
    // client object ID for a brand new wl_buffer on surf2.
    s.c.req(b1, wl_buffer::REQ_DESTROY, vec![]);
    s.sync();
    let params2 = s.params(1, (W * 4) as u32, 0xbb);
    s.c.req(
        params2,
        zwp_linux_buffer_params_v1::REQ_CREATE_IMMED,
        vec![
            Value::NewId(b1),
            Value::Int(W),
            Value::Int(H),
            Value::Uint(XR24),
            Value::Uint(0),
        ],
    );
    s.attach_commit(surf2, b1);
    let evs2 = wait_for(&host, &woke, |e| {
        e.iter().any(
            |e| matches!(e, WaylandEvent::CommitDmabuf { frame, .. } if frame.commit_id != cid1),
        )
    });
    let (k2, cid2) = evs2
        .iter()
        .find_map(|e| match e {
            WaylandEvent::CommitDmabuf { surface, frame } if frame.commit_id != cid1 => {
                Some((*surface, frame.commit_id))
            }
            _ => None,
        })
        .expect("commit 2");
    assert_ne!(cid1, cid2);

    // Host finishes commit 2 first: surf2's live buffer MUST receive wl_buffer.release even though
    // commit 1 of the destroyed buffer with the same numeric ID is still in flight.
    host.send(WaylandCommand::BufferDone {
        surface: k2,
        buffer_id: b1,
        commit_id: cid2,
    });
    s.until(|e| e.id == b1 && e.name == "release");

    // Later host finishes commit 1: must NOT send a spurious second wl_buffer.release to surf2's ID!
    host.send(WaylandCommand::BufferDone {
        surface: k1,
        buffer_id: b1,
        commit_id: cid1,
    });
    assert!(
        !released(&s.sync(), b1),
        "destroyed buffer's BufferDone must not double-release the reused wl_buffer ID"
    );
}

#[test]
fn drm_syncobj_signal_point_with_sync_file_and_eventfd_works_on_render_node() {
    use crate::linux::compositor::dmabuf::fd_ready;
    use crate::linux::compositor::syncobj::{Drm, TimelineHandle};
    let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/dri/renderD128")
    else {
        return;
    };
    let drm = Arc::new(Drm { fd: f.into() });
    let h1 = drm.create().expect("create timeline 1");
    let h2 = drm.create().expect("create timeline 2");
    let t1 = Arc::new(TimelineHandle::new(Arc::clone(&drm), h1));
    let t2 = Arc::new(TimelineHandle::new(Arc::clone(&drm), h2));

    // Unsignalled point has no acquire fence yet; signalling without fence produces a ready fence.
    assert!(drm.acquire_fence(&(Arc::clone(&t1), 1)).is_none());
    drm.signal_point(&(Arc::clone(&t1), 1), None);
    let sync_file = drm
        .acquire_fence(&(Arc::clone(&t1), 1))
        .expect("signalled point exports sync_file");
    assert!(fd_ready(&sync_file));

    // Point 7 on t2 starts unsignalled; arm eventfd (on Linux 6.6+), then signal WITH `sync_file`
    // (verifying `IMPORT_SYNC_FILE` into a created temp handle rather than handle 0).
    assert!(drm.acquire_fence(&(Arc::clone(&t2), 7)).is_none());
    let efd = drm.point_eventfd(&(Arc::clone(&t2), 7));
    drm.signal_point(&(Arc::clone(&t2), 7), Some(&sync_file));
    let out_fence = drm
        .acquire_fence(&(Arc::clone(&t2), 7))
        .expect("signal_point with sync_file populates timeline point 7");
    assert!(fd_ready(&out_fence));
    if let Some(efd) = efd {
        assert!(
            fd_ready(&efd),
            "syncobj eventfd should fire once point 7 is signalled"
        );
    }
}
