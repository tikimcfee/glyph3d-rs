use super::client::*;
use crate::linux::compositor::*;
use crate::linux::proto::*;
use crate::linux::server::Server;
use crate::linux::wire::*;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

struct World {
    srv: Server,
    comp: Compositor,
    c: Client,
}
impl World {
    fn new() -> World {
        let mut srv = Server::new().unwrap();
        let mut comp =
            Compositor::new(&mut srv.core, OutputInfo::default(), &crate::xkb::US).unwrap();
        let (a, b) = UnixStream::pair().unwrap();
        srv.add_client(&mut comp, a).unwrap();
        World {
            srv,
            comp,
            c: Client::new(b),
        }
    }
    fn pump(&mut self) -> Vec<Ev> {
        for _ in 0..3 {
            self.srv.run_once(&mut self.comp, 20).unwrap();
        }
        self.srv.settle(&mut self.comp);
        self.c.events()
    }
    /// Binds a global by interface name.
    fn bind(&mut self, reg: u32, evs: &[Ev], name: &str, version: u32) -> u32 {
        let g = evs
            .iter()
            .find(|e| e.name == "global" && e.args[1].as_str() == name)
            .unwrap_or_else(|| panic!("no global {name}"));
        let gname = g.args[0].as_uint();
        let i = find_iface(name);
        let id = self.c.alloc(i);
        self.c.req(
            reg,
            wl_registry::REQ_BIND,
            vec![
                Value::Uint(gname),
                Value::NewIdDyn {
                    interface: name.into(),
                    version,
                    id,
                },
            ],
        );
        id
    }
    fn setup(&mut self) -> (u32, Vec<Ev>) {
        let reg = self.c.create(
            1,
            wl_display::REQ_GET_REGISTRY,
            &wl_registry::INTERFACE,
            vec![],
        );
        let evs = self.pump();
        (reg, evs)
    }
}
fn memfile(tag: &str, data: &[u8]) -> (OwnedFd, std::fs::File, std::path::PathBuf) {
    let p = std::env::temp_dir().join(format!("wsrv-comp-{}-{tag}", std::process::id()));
    let mut f = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&p)
        .unwrap();
    f.write_all(data).unwrap();
    (OwnedFd::from(f.try_clone().unwrap()), f, p)
}
fn named<'a>(evs: &'a [Ev], n: &str) -> Vec<&'a Ev> {
    evs.iter().filter(|e| e.name == n).collect()
}

struct Win {
    surf: u32,
    xdg: u32,
    top: u32,
}
fn open_window(w: &mut World, reg: u32, evs: &[Ev]) -> (Win, u32, u32) {
    let comp = w.bind(reg, evs, "wl_compositor", 6);
    let shm = w.bind(reg, evs, "wl_shm", 1);
    let wm = w.bind(reg, evs, "xdg_wm_base", 6);
    let surf = w.c.create(
        comp,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let xdg = w.c.create(
        wm,
        xdg_wm_base::REQ_GET_XDG_SURFACE,
        &xdg_surface::INTERFACE,
        vec![Value::Object(surf)],
    );
    let top = w.c.create(
        xdg,
        xdg_surface::REQ_GET_TOPLEVEL,
        &xdg_toplevel::INTERFACE,
        vec![],
    );
    w.c.req(
        top,
        xdg_toplevel::REQ_SET_TITLE,
        vec![Value::Str(Some("hello".into()))],
    );
    w.c.req(
        top,
        xdg_toplevel::REQ_SET_APP_ID,
        vec![Value::Str(Some("app.test".into()))],
    );
    w.c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    (Win { surf, xdg, top }, shm, wm)
}

#[test]
fn window_configure_ack_buffer_map_release() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    assert_eq!(named(&evs, "global").len(), 16);
    let (win, shm, _wm) = open_window(&mut w, reg, &evs);
    let evs = w.pump();
    let conf = named(&evs, "configure");
    assert_eq!(conf.len(), 2); // toplevel + xdg_surface
    let serial = conf.iter().find(|e| e.iface == "xdg_surface").unwrap().args[0].as_uint();
    let ui = w.comp.take_events();
    assert!(ui.iter().any(|e| matches!(e, UiEvent::ToplevelNew { .. })));
    assert!(ui
        .iter()
        .any(|e| matches!(e, UiEvent::ToplevelTitle { title, .. } if title == "hello")));
    w.c.req(
        win.xdg,
        xdg_surface::REQ_ACK_CONFIGURE,
        vec![Value::Uint(serial)],
    );
    // a 4x2 XRGB buffer
    let px: Vec<u8> = (0..32u8).collect();
    let (fd, _f, path) = memfile("buf", &px);
    let pool = w.c.create(
        shm,
        wl_shm::REQ_CREATE_POOL,
        &wl_shm_pool::INTERFACE,
        vec![Value::Fd(fd), Value::Int(32)],
    );
    let buf = w.c.create(
        pool,
        wl_shm_pool::REQ_CREATE_BUFFER,
        &wl_buffer::INTERFACE,
        vec![
            Value::Int(0),
            Value::Int(4),
            Value::Int(2),
            Value::Int(16),
            Value::Uint(1),
        ],
    );
    w.c.req(
        win.surf,
        wl_surface::REQ_ATTACH,
        vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
    );
    w.c.req(
        win.surf,
        wl_surface::REQ_DAMAGE_BUFFER,
        vec![Value::Int(0), Value::Int(0), Value::Int(4), Value::Int(2)],
    );
    let cb = w.c.create(
        win.surf,
        wl_surface::REQ_FRAME,
        &wl_callback::INTERFACE,
        vec![],
    );
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = w.pump();
    assert_eq!(named(&evs, "release").len(), 1);
    let ui = w.comp.take_events();
    assert!(ui.iter().any(|e| matches!(e, UiEvent::Mapped { .. })));
    let frame = ui
        .iter()
        .find_map(|e| match e {
            UiEvent::Commit {
                buffer: BufferUpdate::Attach(f),
                ..
            } => Some(f),
            _ => None,
        })
        .expect("frame");
    assert_eq!((frame.width, frame.height), (4, 2));
    assert_eq!(frame.data, px);
    // frame callback fires on frame_done
    w.comp.frame_done(&mut w.srv.core, (1, win.surf), 1234);
    let evs = w.pump();
    let done = evs.iter().find(|e| e.id == cb && e.name == "done").unwrap();
    assert_eq!(done.args[0].as_uint(), 1234);
    // host resizes the window
    w.comp.configure_toplevel(
        &mut w.srv.core,
        (1, win.surf),
        800,
        600,
        &[STATE_ACTIVATED_FOR_TEST],
    );
    let evs = w.pump();
    let c = named(&evs, "configure");
    assert_eq!(c[0].id, win.top);
    assert_eq!((c[0].args[0].as_int(), c[0].args[1].as_int()), (800, 600));
    // partial damage copies only the damaged rows
    w.c.req(
        win.surf,
        wl_surface::REQ_ATTACH,
        vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
    );
    w.c.req(
        win.surf,
        wl_surface::REQ_DAMAGE_BUFFER,
        vec![Value::Int(0), Value::Int(1), Value::Int(4), Value::Int(1)],
    );
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = w.pump();
    assert_eq!(
        named(&evs, "release").len(),
        1,
        "every shm commit releases its buffer"
    );
    let ui = w.comp.take_events();
    let frame = ui
        .iter()
        .find_map(|e| match e {
            UiEvent::Commit {
                buffer: BufferUpdate::Attach(f),
                ..
            } => Some(f),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        frame.data, px,
        "partial damage still delivers the whole buffer"
    );
    std::fs::remove_file(path).unwrap();
}
const STATE_ACTIVATED_FOR_TEST: u32 = xdg::STATE_ACTIVATED;

#[test]
fn buffer_before_ack_is_an_error() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let (win, shm, _) = open_window(&mut w, reg, &evs);
    w.pump();
    let (fd, _f, path) = memfile("early", &[0u8; 16]);
    let pool = w.c.create(
        shm,
        wl_shm::REQ_CREATE_POOL,
        &wl_shm_pool::INTERFACE,
        vec![Value::Fd(fd), Value::Int(16)],
    );
    let buf = w.c.create(
        pool,
        wl_shm_pool::REQ_CREATE_BUFFER,
        &wl_buffer::INTERFACE,
        vec![
            Value::Int(0),
            Value::Int(2),
            Value::Int(2),
            Value::Int(8),
            Value::Uint(0),
        ],
    );
    w.c.req(
        win.surf,
        wl_surface::REQ_ATTACH,
        vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
    );
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = w.pump();
    let e = named(&evs, "error");
    assert_eq!(e.len(), 1);
    assert_eq!(
        e[0].args[1].as_uint(),
        xdg_surface::ERROR_UNCONFIGURED_BUFFER
    );
    assert!(w.srv.core.client_ids().is_empty());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn truncated_pool_kills_the_client_not_the_server() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let (win, shm, _) = open_window(&mut w, reg, &evs);
    let evs = w.pump();
    let serial = evs
        .iter()
        .find(|e| e.iface == "xdg_surface" && e.name == "configure")
        .unwrap()
        .args[0]
        .as_uint();
    w.c.req(
        win.xdg,
        xdg_surface::REQ_ACK_CONFIGURE,
        vec![Value::Uint(serial)],
    );
    let (fd, f, path) = memfile("trunc", &vec![7u8; 16384]);
    let pool = w.c.create(
        shm,
        wl_shm::REQ_CREATE_POOL,
        &wl_shm_pool::INTERFACE,
        vec![Value::Fd(fd), Value::Int(16384)],
    );
    let buf = w.c.create(
        pool,
        wl_shm_pool::REQ_CREATE_BUFFER,
        &wl_buffer::INTERFACE,
        vec![
            Value::Int(0),
            Value::Int(64),
            Value::Int(64),
            Value::Int(256),
            Value::Uint(0),
        ],
    );
    w.pump();
    f.set_len(0).unwrap();
    w.c.req(
        win.surf,
        wl_surface::REQ_ATTACH,
        vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
    );
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = w.pump();
    assert_eq!(named(&evs, "error").len(), 1);
    assert!(w.srv.core.client_ids().is_empty());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn popup_is_positioned_and_grab_dismissed() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let (win, _shm, wm) = open_window(&mut w, reg, &evs);
    let comp_id =
        w.c.ifaces
            .iter()
            .find(|(_, i)| i.name == "wl_compositor")
            .map(|(id, _)| *id)
            .unwrap();
    let seat = w.bind(reg, &evs, "wl_seat", 8);
    w.pump();
    let pos = w.c.create(
        wm,
        xdg_wm_base::REQ_CREATE_POSITIONER,
        &xdg_positioner::INTERFACE,
        vec![],
    );
    w.c.req(
        pos,
        xdg_positioner::REQ_SET_SIZE,
        vec![Value::Int(100), Value::Int(50)],
    );
    w.c.req(
        pos,
        xdg_positioner::REQ_SET_ANCHOR_RECT,
        vec![
            Value::Int(10),
            Value::Int(10),
            Value::Int(40),
            Value::Int(20),
        ],
    );
    w.c.req(
        pos,
        xdg_positioner::REQ_SET_ANCHOR,
        vec![Value::Uint(xdg_positioner::ANCHOR_BOTTOM_LEFT)],
    );
    w.c.req(
        pos,
        xdg_positioner::REQ_SET_GRAVITY,
        vec![Value::Uint(xdg_positioner::GRAVITY_BOTTOM_RIGHT)],
    );
    let psurf = w.c.create(
        comp_id,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let pxdg = w.c.create(
        wm,
        xdg_wm_base::REQ_GET_XDG_SURFACE,
        &xdg_surface::INTERFACE,
        vec![Value::Object(psurf)],
    );
    let popup = w.c.create(
        pxdg,
        xdg_surface::REQ_GET_POPUP,
        &xdg_popup::INTERFACE,
        vec![Value::Object(win.xdg), Value::Object(pos)],
    );
    w.c.req(
        popup,
        xdg_popup::REQ_GRAB,
        vec![Value::Object(seat), Value::Uint(1)],
    );
    w.c.req(psurf, wl_surface::REQ_COMMIT, vec![]);
    let evs = w.pump();
    let c = evs
        .iter()
        .find(|e| e.iface == "xdg_popup" && e.name == "configure")
        .unwrap();
    assert_eq!(
        (
            c.args[0].as_int(),
            c.args[1].as_int(),
            c.args[2].as_int(),
            c.args[3].as_int()
        ),
        (10, 30, 100, 50)
    );
    w.comp.dismiss_popup(&mut w.srv.core, (1, psurf));
    let evs = w.pump();
    assert_eq!(named(&evs, "popup_done").len(), 1);
}

#[test]
fn seat_keyboard_and_pointer_events() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let (win, _shm, _) = open_window(&mut w, reg, &evs);
    let seat = w.bind(reg, &evs, "wl_seat", 8);
    let kb = w.c.create(
        seat,
        wl_seat::REQ_GET_KEYBOARD,
        &wl_keyboard::INTERFACE,
        vec![],
    );
    let ptr = w.c.create(
        seat,
        wl_seat::REQ_GET_POINTER,
        &wl_pointer::INTERFACE,
        vec![],
    );
    let evs = w.pump();
    let keymap = evs.iter().find(|e| e.name == "keymap").unwrap();
    assert_eq!(keymap.id, kb);
    let size = keymap.args[2].as_uint() as usize;
    let Value::Fd(fd) = &keymap.args[1] else {
        panic!()
    };
    let mut text = String::new();
    use std::io::Seek;
    let mut f = std::fs::File::from(fd.try_clone().unwrap());
    f.seek(std::io::SeekFrom::Start(0)).unwrap();
    f.read_to_string(&mut text).unwrap();
    assert_eq!(text.len(), size);
    assert!(text.starts_with("xkb_keymap {") && text.ends_with("\0"));
    assert_eq!(named(&evs, "repeat_info").len(), 1);
    // focus + typing shift+a
    w.comp.keyboard_focus(&mut w.srv.core, Some((1, win.surf)));
    w.comp.key(&mut w.srv.core, 10, 42, true);
    w.comp.key(&mut w.srv.core, 11, 30, true);
    w.comp.key(&mut w.srv.core, 12, 30, false);
    let evs = w.pump();
    let names: Vec<&str> = evs.iter().map(|e| e.name).collect();
    assert_eq!(
        names,
        ["enter", "modifiers", "key", "modifiers", "key", "key"]
    );
    assert_eq!(evs[3].args[1].as_uint(), 1); // shift depressed
                                             // pointer
    w.comp
        .pointer_enter(&mut w.srv.core, (1, win.surf), 5.5, 6.0);
    w.comp.pointer_motion(&mut w.srv.core, 20, 7.0, 8.0);
    w.comp.pointer_button(&mut w.srv.core, 21, 0x110, true);
    w.comp.pointer_scroll(&mut w.srv.core, 22, 3.0, 10.0);
    let evs = w.pump();
    let p: Vec<&str> = evs.iter().filter(|e| e.id == ptr).map(|e| e.name).collect();
    assert_eq!(
        p,
        [
            "enter",
            "frame",
            "motion",
            "frame",
            "button",
            "frame",
            "axis_source",
            "axis",
            "axis",
            "frame"
        ]
    );
    assert_eq!(evs[0].args[2].as_f64(), 5.5);
}

#[test]
fn sync_subsurface_commit_waits_for_parent() {
    let mut w = World::new();
    let (reg, evs0) = w.setup();
    let (win, shm, _) = open_window(&mut w, reg, &evs0);
    let evs = w.pump();
    let serial = evs
        .iter()
        .find(|e| e.iface == "xdg_surface" && e.name == "configure")
        .unwrap()
        .args[0]
        .as_uint();
    w.c.req(
        win.xdg,
        xdg_surface::REQ_ACK_CONFIGURE,
        vec![Value::Uint(serial)],
    );
    let sub = w.bind(reg, &evs0, "wl_subcompositor", 1);
    let comp_id =
        w.c.ifaces
            .iter()
            .find(|(_, i)| i.name == "wl_compositor")
            .map(|(id, _)| *id)
            .unwrap();
    let child = w.c.create(
        comp_id,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let ss = w.c.create(
        sub,
        wl_subcompositor::REQ_GET_SUBSURFACE,
        &wl_subsurface::INTERFACE,
        vec![Value::Object(child), Value::Object(win.surf)],
    );
    w.c.req(
        ss,
        wl_subsurface::REQ_SET_POSITION,
        vec![Value::Int(30), Value::Int(40)],
    );
    let (fd, _f, path) = memfile("sub", &[1u8; 16]);
    let pool = w.c.create(
        shm,
        wl_shm::REQ_CREATE_POOL,
        &wl_shm_pool::INTERFACE,
        vec![Value::Fd(fd), Value::Int(16)],
    );
    let buf = w.c.create(
        pool,
        wl_shm_pool::REQ_CREATE_BUFFER,
        &wl_buffer::INTERFACE,
        vec![
            Value::Int(0),
            Value::Int(2),
            Value::Int(2),
            Value::Int(8),
            Value::Uint(0),
        ],
    );
    w.c.req(
        child,
        wl_surface::REQ_ATTACH,
        vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
    );
    w.c.req(child, wl_surface::REQ_COMMIT, vec![]);
    w.pump();
    assert!(!w
        .comp
        .take_events()
        .iter()
        .any(|e| matches!(e, UiEvent::Commit { surface, .. } if *surface == (1, child))));
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    w.pump();
    let ui = w.comp.take_events();
    assert!(ui.iter().any(|e| matches!(e, UiEvent::Commit { surface, buffer: BufferUpdate::Attach(_), .. } if *surface == (1, child))));
    let tree = ui
        .iter()
        .find_map(|e| match e {
            UiEvent::SubsurfaceTree { stack, .. } => Some(stack),
            _ => None,
        })
        .unwrap();
    assert_eq!(tree.len(), 2);
    assert_eq!(tree[1].unwrap(), ((1, child), (30, 40)));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn clipboard_selection_between_clients() {
    let mut w = World::new();
    // second client
    let (a, b) = UnixStream::pair().unwrap();
    w.srv.add_client(&mut w.comp, a).unwrap();
    let mut c2 = Client::new(b);
    // client 1: window, data device, a source
    let (reg, evs) = w.setup();
    let (win1, _shm, _) = open_window(&mut w, reg, &evs);
    let seat1 = w.bind(reg, &evs, "wl_seat", 8);
    let mgr1 = w.bind(reg, &evs, "wl_data_device_manager", 3);
    let dev1 = w.c.create(
        mgr1,
        wl_data_device_manager::REQ_GET_DATA_DEVICE,
        &wl_data_device::INTERFACE,
        vec![Value::Object(seat1)],
    );
    w.pump();
    w.comp.keyboard_focus(&mut w.srv.core, Some((1, win1.surf)));
    w.pump();
    let src = w.c.create(
        mgr1,
        wl_data_device_manager::REQ_CREATE_DATA_SOURCE,
        &wl_data_source::INTERFACE,
        vec![],
    );
    w.c.req(
        src,
        wl_data_source::REQ_OFFER,
        vec![Value::Str(Some("text/plain;charset=utf-8".into()))],
    );
    w.c.req(
        dev1,
        wl_data_device::REQ_SET_SELECTION,
        vec![Value::Object(src), Value::Uint(1)],
    );
    w.pump();
    // client 2: window with keyboard focus and a data device
    let reg2 = c2.create(
        1,
        wl_display::REQ_GET_REGISTRY,
        &wl_registry::INTERFACE,
        vec![],
    );
    for _ in 0..3 {
        w.srv.run_once(&mut w.comp, 20).unwrap();
    }
    let evs2 = c2.events();
    let bind2 = |c2: &mut Client, name: &str, v: u32| {
        let g = evs2
            .iter()
            .find(|e| e.name == "global" && e.args[1].as_str() == name)
            .unwrap();
        let id = c2.alloc(find_iface(name));
        c2.req(
            reg2,
            wl_registry::REQ_BIND,
            vec![
                Value::Uint(g.args[0].as_uint()),
                Value::NewIdDyn {
                    interface: name.into(),
                    version: v,
                    id,
                },
            ],
        );
        id
    };
    let comp2 = bind2(&mut c2, "wl_compositor", 6);
    let wm2 = bind2(&mut c2, "xdg_wm_base", 6);
    let seat2 = bind2(&mut c2, "wl_seat", 8);
    let mgr2 = bind2(&mut c2, "wl_data_device_manager", 3);
    let surf2 = c2.create(
        comp2,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let _ = wm2;
    let dev2 = c2.create(
        mgr2,
        wl_data_device_manager::REQ_GET_DATA_DEVICE,
        &wl_data_device::INTERFACE,
        vec![Value::Object(seat2)],
    );
    for _ in 0..3 {
        w.srv.run_once(&mut w.comp, 20).unwrap();
    }
    c2.events();
    w.comp.keyboard_focus(&mut w.srv.core, Some((2, surf2)));
    for _ in 0..3 {
        w.srv.run_once(&mut w.comp, 20).unwrap();
    }
    w.srv.settle(&mut w.comp);
    let evs = c2.events();
    let names: Vec<&str> = evs
        .iter()
        .filter(|e| e.id == dev2 || e.iface == "wl_data_offer")
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["data_offer", "offer", "selection"]);
    let offer = evs.iter().find(|e| e.name == "selection").unwrap().args[0].as_uint();
    assert!(offer >= 0xff00_0000);
    // receive: client 1's source gets send with a usable fd
    let (rd, wr) = {
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        extern "C" {
            fn pipe(fds: *mut i32) -> i32;
        }
        // SAFETY: `fds` is a live two-int array, as pipe requires.
        assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: pipe succeeded, so both fds are fresh and owned only by us.
        unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        }
    };
    c2.req(
        offer,
        wl_data_offer::REQ_RECEIVE,
        vec![
            Value::Str(Some("text/plain;charset=utf-8".into())),
            Value::Fd(OwnedFd::from(wr)),
        ],
    );
    for _ in 0..3 {
        w.srv.run_once(&mut w.comp, 20).unwrap();
    }
    w.srv.settle(&mut w.comp);
    let evs = w.c.events();
    let send = evs
        .iter()
        .find(|e| e.id == src && e.name == "send")
        .expect("send event");
    assert_eq!(send.args[0].as_str(), "text/plain;charset=utf-8");
    let Value::Fd(fd) = &send.args[1] else {
        panic!()
    };
    std::fs::File::from(fd.try_clone().unwrap())
        .write_all(b"pasted")
        .unwrap();
    drop(evs);
    let mut text = String::new();
    let mut rd = rd;
    rd.read_to_string(&mut text).unwrap();
    assert_eq!(text, "pasted");
    let _ = win1;
}

fn pipe() -> (std::fs::File, OwnedFd) {
    use std::os::fd::FromRawFd;
    let mut fds = [0i32; 2];
    extern "C" {
        fn pipe(fds: *mut i32) -> i32;
    }
    // SAFETY: `fds` is a live two-int array, as pipe requires.
    assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: pipe succeeded, so both fds are fresh and owned only by us.
    unsafe {
        (
            std::fs::File::from_raw_fd(fds[0]),
            OwnedFd::from_raw_fd(fds[1]),
        )
    }
}
fn turn(w: &mut World) {
    for _ in 0..3 {
        w.srv.run_once(&mut w.comp, 20).unwrap();
    }
    w.srv.settle(&mut w.comp);
}

/// A second client with its own registry; `bind` binds a global by name.
struct Other {
    c: Client,
    reg: u32,
    globals: Vec<Ev>,
}
impl Other {
    fn join(w: &mut World) -> Other {
        let (a, b) = UnixStream::pair().unwrap();
        w.srv.add_client(&mut w.comp, a).unwrap();
        let mut c = Client::new(b);
        let reg = c.create(
            1,
            wl_display::REQ_GET_REGISTRY,
            &wl_registry::INTERFACE,
            vec![],
        );
        turn(w);
        let globals = c.events();
        Other { c, reg, globals }
    }
    fn bind(&mut self, name: &str, v: u32) -> u32 {
        let g = self
            .globals
            .iter()
            .find(|e| e.name == "global" && e.args[1].as_str() == name)
            .unwrap();
        let gname = g.args[0].as_uint();
        let id = self.c.alloc(find_iface(name));
        self.c.req(
            self.reg,
            wl_registry::REQ_BIND,
            vec![
                Value::Uint(gname),
                Value::NewIdDyn {
                    interface: name.into(),
                    version: v,
                    id,
                },
            ],
        );
        id
    }
    /// A surface, a clipboard device and a primary-selection device.
    fn devices(&mut self) -> (u32, u32, u32) {
        let comp = self.bind("wl_compositor", 6);
        let seat = self.bind("wl_seat", 8);
        let mgr = self.bind("wl_data_device_manager", 3);
        let pmgr = self.bind("zwp_primary_selection_device_manager_v1", 1);
        let surf = self.c.create(
            comp,
            wl_compositor::REQ_CREATE_SURFACE,
            &wl_surface::INTERFACE,
            vec![],
        );
        let _keyboard = self.c.create(
            seat,
            wl_seat::REQ_GET_KEYBOARD,
            &wl_keyboard::INTERFACE,
            vec![],
        );
        let dev = self.c.create(
            mgr,
            wl_data_device_manager::REQ_GET_DATA_DEVICE,
            &wl_data_device::INTERFACE,
            vec![Value::Object(seat)],
        );
        let pdev = self.c.create(
            pmgr,
            zwp_primary_selection_device_manager_v1::REQ_GET_DEVICE,
            &zwp_primary_selection_device_v1::INTERFACE,
            vec![Value::Object(seat)],
        );
        (surf, dev, pdev)
    }
    /// The offer of the last `selection` event of `dev`.
    fn selection(evs: &[Ev], dev: u32) -> u32 {
        evs.iter()
            .rfind(|e| e.id == dev && e.name == "selection")
            .expect("selection event")
            .args[0]
            .as_uint()
    }
    fn paste(&mut self, w: &mut World, offer: u32, primary: bool, mime: &str) -> String {
        let (mut rd, wr) = pipe();
        let op = if primary {
            zwp_primary_selection_offer_v1::REQ_RECEIVE
        } else {
            wl_data_offer::REQ_RECEIVE
        };
        self.c.req(
            offer,
            op,
            vec![Value::Str(Some(mime.into())), Value::Fd(wr)],
        );
        turn(w);
        let mut text = String::new();
        rd.read_to_string(&mut text).unwrap();
        text
    }
}

/// Text a host app copied is every Wayland client's selection, offered as the usual text types,
/// for the clipboard and the primary selection; it comes before the keyboard enter.
#[test]
fn host_text_is_the_clients_selection() {
    let mut w = World::new();
    let _ = w.setup();
    let mut o = Other::join(&mut w);
    let (surf, dev, pdev) = o.devices();
    turn(&mut w);
    o.c.events();
    w.comp
        .set_host_selection(&mut w.srv.core, Board::Clipboard, "from a host app".into());
    w.comp
        .set_host_selection(&mut w.srv.core, Board::Primary, "selected in host".into());
    turn(&mut w);
    assert!(o.c.events().is_empty(), "no selection before the keyboard");
    w.comp.keyboard_focus(&mut w.srv.core, Some((2, surf)));
    turn(&mut w);
    let evs = o.c.events();
    let order: Vec<&str> = evs
        .iter()
        .filter(|e| e.name == "selection" || e.name == "enter")
        .map(|e| e.name)
        .collect();
    assert_eq!(order, ["selection", "selection", "enter"], "{order:?}");
    let offer = Other::selection(&evs, dev);
    let mimes: Vec<&str> = evs
        .iter()
        .filter(|e| e.id == offer && e.name == "offer")
        .map(|e| e.args[0].as_str())
        .collect();
    assert_eq!(mimes, crate::linux::compositor::data::TEXT_MIMES);
    for mime in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
        assert_eq!(o.paste(&mut w, offer, false, mime), "from a host app");
    }
    let poffer = Other::selection(&evs, pdev);
    assert_eq!(
        o.paste(&mut w, poffer, true, "text/plain;charset=utf-8"),
        "selected in host"
    );
    // a newer host copy: the focused client hears it at once, the old offer is stale (closed unanswered)
    w.comp
        .set_host_selection(&mut w.srv.core, Board::Clipboard, "second".into());
    turn(&mut w);
    let evs = o.c.events();
    let newer = Other::selection(&evs, dev);
    assert_ne!(newer, offer);
    assert_eq!(o.paste(&mut w, offer, false, "text/plain"), "");
    assert_eq!(o.paste(&mut w, newer, false, "text/plain"), "second");
}

/// A client's copy is read once for the host (UiEvent::Selection), other clients paste it from the
/// source, and when the source goes (its app quit) its text stays the selection.
#[test]
fn client_selection_reaches_the_host_and_outlives_its_source() {
    let mut w = World::new();
    let reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let r2 = reads.clone();
    w.comp
        .set_selection_reader(std::sync::Arc::new(move |b, g, t| {
            r2.lock().unwrap().push((b, g, t))
        }));
    let (reg, evs) = w.setup();
    let (surf1, _, _) = open_window(&mut w, reg, &evs);
    let seat1 = w.bind(reg, &evs, "wl_seat", 8);
    let mgr1 = w.bind(reg, &evs, "wl_data_device_manager", 3);
    let dev1 = w.c.create(
        mgr1,
        wl_data_device_manager::REQ_GET_DATA_DEVICE,
        &wl_data_device::INTERFACE,
        vec![Value::Object(seat1)],
    );
    let mut o = Other::join(&mut w);
    let (surf2, dev2, _) = o.devices();
    turn(&mut w);
    // Unfocused client 1 cannot hijack the selection while client 2 holds keyboard focus.
    w.comp.keyboard_focus(&mut w.srv.core, Some((2, surf2)));
    turn(&mut w);
    let bogus = w.c.create(
        mgr1,
        wl_data_device_manager::REQ_CREATE_DATA_SOURCE,
        &wl_data_source::INTERFACE,
        vec![],
    );
    w.c.req(
        bogus,
        wl_data_source::REQ_OFFER,
        vec![Value::Str(Some("text/plain;charset=utf-8".into()))],
    );
    w.c.req(
        dev1,
        wl_data_device::REQ_SET_SELECTION,
        vec![Value::Object(bogus), Value::Uint(1)],
    );
    turn(&mut w);
    assert!(
        w.c.events()
            .iter()
            .any(|e| e.id == bogus && e.name == "cancelled"),
        "unfocused client set_selection must be cancelled"
    );
    assert!(reads.lock().unwrap().is_empty());

    // Now focus client 1 so it may copy, then switch focus to client 2 to paste.
    w.comp
        .keyboard_focus(&mut w.srv.core, Some((1, surf1.surf)));
    turn(&mut w);
    o.c.events();
    // client 1 copies: offers html and text; the server asks for the text
    let src = w.c.create(
        mgr1,
        wl_data_device_manager::REQ_CREATE_DATA_SOURCE,
        &wl_data_source::INTERFACE,
        vec![],
    );
    for m in ["text/html", "UTF8_STRING", "text/plain;charset=utf-8"] {
        w.c.req(
            src,
            wl_data_source::REQ_OFFER,
            vec![Value::Str(Some(m.into()))],
        );
    }
    w.c.req(
        dev1,
        wl_data_device::REQ_SET_SELECTION,
        vec![Value::Object(src), Value::Uint(1)],
    );
    turn(&mut w);
    let evs = w.c.events();
    let send = evs
        .iter()
        .find(|e| e.id == src && e.name == "send")
        .expect("the server reads the copy");
    assert_eq!(send.args[0].as_str(), "text/plain;charset=utf-8");
    let Value::Fd(fd) = &send.args[1] else {
        panic!()
    };
    std::fs::File::from(fd.try_clone().unwrap())
        .write_all("copied in a client ✓".as_bytes())
        .unwrap();
    drop(evs);
    let read = loop {
        if let Some(r) = reads.lock().unwrap().pop() {
            break r;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(read.0, Board::Clipboard);
    w.comp
        .selection_read(&mut w.srv.core, read.0, read.1, read.2);
    let got: Vec<String> = w
        .comp
        .take_events()
        .into_iter()
        .filter_map(|e| match e {
            UiEvent::Selection {
                board: Board::Clipboard,
                text,
            } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(got, ["copied in a client ✓"]);
    // client 2 gets keyboard focus and pastes html straight from the source
    w.comp.keyboard_focus(&mut w.srv.core, Some((2, surf2)));
    turn(&mut w);
    let evs = o.c.events();
    let offer = Other::selection(&evs, dev2);
    let mimes: Vec<&str> = evs
        .iter()
        .filter(|e| e.id == offer && e.name == "offer")
        .map(|e| e.args[0].as_str())
        .collect();
    assert_eq!(
        mimes,
        ["text/html", "UTF8_STRING", "text/plain;charset=utf-8"]
    );
    let (mut rd, wr) = pipe();
    o.c.req(
        offer,
        wl_data_offer::REQ_RECEIVE,
        vec![Value::Str(Some("text/html".into())), Value::Fd(wr)],
    );
    turn(&mut w);
    let evs = w.c.events();
    let send = evs
        .iter()
        .find(|e| e.id == src && e.name == "send")
        .expect("send to the source");
    assert_eq!(send.args[0].as_str(), "text/html");
    let Value::Fd(fd) = &send.args[1] else {
        panic!()
    };
    std::fs::File::from(fd.try_clone().unwrap())
        .write_all(b"<b>x</b>")
        .unwrap();
    drop(evs);
    let mut html = String::new();
    rd.read_to_string(&mut html).unwrap();
    assert_eq!(html, "<b>x</b>");
    // client 1 quits: client 2 is offered the text the compositor kept, and pastes it
    drop(std::mem::replace(
        &mut w.c,
        Client::new(UnixStream::pair().unwrap().0),
    ));
    turn(&mut w);
    let evs = o.c.events();
    let kept = Other::selection(&evs, dev2);
    assert_ne!(kept, offer);
    assert_eq!(
        o.paste(&mut w, kept, false, "text/plain;charset=utf-8"),
        "copied in a client ✓"
    );
    assert!(
        w.comp
            .take_events()
            .iter()
            .all(|e| !matches!(e, UiEvent::Selection { .. })),
        "the kept text is not news to the host"
    );
}

/// A source destroyed before its text was read: the text, when it arrives, is the selection.
/// A clear (set_selection null) and a new copy make an old read stale.
#[test]
fn selection_read_after_the_source_went() {
    let mut w = World::new();
    let reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let r2 = reads.clone();
    w.comp
        .set_selection_reader(std::sync::Arc::new(move |b, g, t| {
            r2.lock().unwrap().push((b, g, t))
        }));
    let (reg, evs) = w.setup();
    let (surf1, _, _) = open_window(&mut w, reg, &evs);
    let seat1 = w.bind(reg, &evs, "wl_seat", 8);
    let pmgr = w.bind(reg, &evs, "zwp_primary_selection_device_manager_v1", 1);
    let pdev = w.c.create(
        pmgr,
        zwp_primary_selection_device_manager_v1::REQ_GET_DEVICE,
        &zwp_primary_selection_device_v1::INTERFACE,
        vec![Value::Object(seat1)],
    );
    turn(&mut w);
    w.comp
        .keyboard_focus(&mut w.srv.core, Some((1, surf1.surf)));
    turn(&mut w);
    let src = w.c.create(
        pmgr,
        zwp_primary_selection_device_manager_v1::REQ_CREATE_SOURCE,
        &zwp_primary_selection_source_v1::INTERFACE,
        vec![],
    );
    w.c.req(
        src,
        zwp_primary_selection_source_v1::REQ_OFFER,
        vec![Value::Str(Some("text/plain".into()))],
    );
    w.c.req(
        pdev,
        zwp_primary_selection_device_v1::REQ_SET_SELECTION,
        vec![Value::Object(src), Value::Uint(1)],
    );
    turn(&mut w);
    let evs = w.c.events();
    let send = evs
        .iter()
        .find(|e| e.id == src && e.name == "send")
        .expect("the server reads the selection");
    let Value::Fd(fd) = &send.args[1] else {
        panic!()
    };
    let fd = fd.try_clone().unwrap();
    drop(evs);
    w.c.req(src, zwp_primary_selection_source_v1::REQ_DESTROY, vec![]);
    turn(&mut w);
    std::fs::File::from(fd).write_all(b"late").unwrap();
    let read = loop {
        if let Some(r) = reads.lock().unwrap().pop() {
            break r;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(read.0, Board::Primary);
    let generation = read.1;
    w.comp
        .selection_read(&mut w.srv.core, read.0, read.1, read.2);
    assert!(w.comp.take_events().iter().any(
        |e| matches!(e, UiEvent::Selection { board: Board::Primary, text } if text == "late")
    ));
    let mut o = Other::join(&mut w);
    let (surf, _, opdev) = o.devices();
    turn(&mut w);
    w.comp.keyboard_focus(&mut w.srv.core, Some((2, surf)));
    turn(&mut w);
    let evs = o.c.events();
    let offer = Other::selection(&evs, opdev);
    assert_eq!(o.paste(&mut w, offer, true, "text/plain"), "late");
    // Drain prior connect/paste events so we test only the stale selection_read below.
    let _ = w.comp.take_events();
    // the same read again (stale now): nothing
    w.comp
        .selection_read(&mut w.srv.core, Board::Primary, generation, "again".into());
    assert!(w.comp.take_events().is_empty());
}

#[test]
fn viewport_fractional_scale_cursor_shape_decoration() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let (win, shm, _) = open_window(&mut w, reg, &evs);
    let seat = w.bind(reg, &evs, "wl_seat", 8);
    let vpr = w.bind(reg, &evs, "wp_viewporter", 1);
    let frac = w.bind(reg, &evs, "wp_fractional_scale_manager_v1", 1);
    let shape = w.bind(reg, &evs, "wp_cursor_shape_manager_v1", 1);
    let deco = w.bind(reg, &evs, "zxdg_decoration_manager_v1", 1);
    let ptr = w.c.create(
        seat,
        wl_seat::REQ_GET_POINTER,
        &wl_pointer::INTERFACE,
        vec![],
    );
    let dev = w.c.create(
        shape,
        wp_cursor_shape_manager_v1::REQ_GET_POINTER,
        &wp_cursor_shape_device_v1::INTERFACE,
        vec![Value::Object(ptr)],
    );
    let td = w.c.create(
        deco,
        zxdg_decoration_manager_v1::REQ_GET_TOPLEVEL_DECORATION,
        &zxdg_toplevel_decoration_v1::INTERFACE,
        vec![Value::Object(win.top)],
    );
    let fs = w.c.create(
        frac,
        wp_fractional_scale_manager_v1::REQ_GET_FRACTIONAL_SCALE,
        &wp_fractional_scale_v1::INTERFACE,
        vec![Value::Object(win.surf)],
    );
    let vp = w.c.create(
        vpr,
        wp_viewporter::REQ_GET_VIEWPORT,
        &wp_viewport::INTERFACE,
        vec![Value::Object(win.surf)],
    );
    let evs = w.pump();
    let ser = evs
        .iter()
        .find(|e| e.iface == "xdg_surface" && e.name == "configure")
        .unwrap()
        .args[0]
        .as_uint();
    // decoration answers server side, fractional scale starts at 1.0
    assert_eq!(
        evs.iter().find(|e| e.id == td).unwrap().args[0].as_uint(),
        2
    );
    assert_eq!(
        evs.iter()
            .find(|e| e.id == fs && e.name == "preferred_scale")
            .unwrap()
            .args[0]
            .as_uint(),
        120
    );
    w.comp.set_scale(&mut w.srv.core, 1.3);
    let evs = w.pump();
    assert_eq!(
        evs.iter().find(|e| e.id == fs).unwrap().args[0].as_uint(),
        156
    );
    // the configure and a 8x4 buffer shown at 4x2 logical through the viewport
    let (fd, _f, path) = memfile("vp", &[9u8; 128]);
    let pool = w.c.create(
        shm,
        wl_shm::REQ_CREATE_POOL,
        &wl_shm_pool::INTERFACE,
        vec![Value::Fd(fd), Value::Int(128)],
    );
    let buf = w.c.create(
        pool,
        wl_shm_pool::REQ_CREATE_BUFFER,
        &wl_buffer::INTERFACE,
        vec![
            Value::Int(0),
            Value::Int(8),
            Value::Int(4),
            Value::Int(32),
            Value::Uint(1),
        ],
    );
    // ack the initial configure first (already sent by open_window's commit)
    w.c.req(
        win.xdg,
        xdg_surface::REQ_ACK_CONFIGURE,
        vec![Value::Uint(ser)],
    );
    w.c.req(
        vp,
        wp_viewport::REQ_SET_DESTINATION,
        vec![Value::Int(4), Value::Int(2)],
    );
    w.c.req(
        win.surf,
        wl_surface::REQ_ATTACH,
        vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
    );
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    w.pump();
    let ui = w.comp.take_events();
    let size = ui
        .iter()
        .rev()
        .find_map(|e| match e {
            UiEvent::Commit { size, .. } => Some(*size),
            _ => None,
        })
        .unwrap();
    assert_eq!(size, (4, 2));
    // bad value is a protocol error
    w.c.req(
        vp,
        wp_viewport::REQ_SET_DESTINATION,
        vec![Value::Int(0), Value::Int(5)],
    );
    let evs = w.pump();
    assert_eq!(named(&evs, "error").len(), 1);
    let _ = (dev, ptr);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn destroyed_surface_never_receives_pointer_or_keyboard_enter() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let seat_id = w.bind(reg, &evs, "wl_seat", 8);
    let ptr = w.c.create(
        seat_id,
        wl_seat::REQ_GET_POINTER,
        &wl_pointer::INTERFACE,
        vec![],
    );
    let kb = w.c.create(
        seat_id,
        wl_seat::REQ_GET_KEYBOARD,
        &wl_keyboard::INTERFACE,
        vec![],
    );
    let (win, _, _) = open_window(&mut w, reg, &evs);
    w.pump();
    // Destroy the wl_surface while client stays alive.
    w.c.req(win.top, xdg_toplevel::REQ_DESTROY, vec![]);
    w.c.req(win.xdg, xdg_surface::REQ_DESTROY, vec![]);
    w.c.req(win.surf, wl_surface::REQ_DESTROY, vec![]);
    w.pump();
    w.c.events();

    // Stale host commands naming the destroyed surface must emit ZERO enter events.
    w.comp
        .pointer_enter(&mut w.srv.core, (1, win.surf), 10.0, 20.0);
    w.comp.keyboard_focus(&mut w.srv.core, Some((1, win.surf)));
    let evs = w.pump();
    assert!(
        !evs.iter()
            .any(|e| (e.id == ptr || e.id == kb) && e.name == "enter"),
        "destroyed surface must never receive enter"
    );
}

#[test]
fn release_all_keys_clears_depressed_modifiers_across_focus_switch() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let seat_id = w.bind(reg, &evs, "wl_seat", 8);
    let kb = w.c.create(
        seat_id,
        wl_seat::REQ_GET_KEYBOARD,
        &wl_keyboard::INTERFACE,
        vec![],
    );
    let (win_a, _, _) = open_window(&mut w, reg, &evs);
    let (win_b, _, _) = open_window(&mut w, reg, &evs);
    w.pump();

    w.comp
        .keyboard_focus(&mut w.srv.core, Some((1, win_a.surf)));
    // Hold Ctrl (29) + Alt (56) on A.
    w.comp.key(&mut w.srv.core, 1, 29, true);
    w.comp.key(&mut w.srv.core, 2, 56, true);
    w.pump();

    // Release all held keys before moving focus to B.
    w.comp.release_all_keys(&mut w.srv.core, 3);
    w.comp
        .keyboard_focus(&mut w.srv.core, Some((1, win_b.surf)));
    let evs = w.pump();
    let last_mods = evs
        .iter()
        .rev()
        .find(|e| e.id == kb && e.name == "modifiers")
        .expect("modifiers event on B");
    assert_eq!(
        last_mods.args[1].as_uint(),
        0,
        "depressed modifiers must be 0 after release_all_keys"
    );
}

#[test]
fn single_pixel_buffer_commits_1x1_argb_frame_and_releases() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let spb = w.bind(reg, &evs, "wp_single_pixel_buffer_manager_v1", 1);
    let (win, _, _) = open_window(&mut w, reg, &evs);
    let evs = w.pump();
    let serial = named(&evs, "configure")
        .iter()
        .find(|e| e.iface == "xdg_surface")
        .unwrap()
        .args[0]
        .as_uint();
    w.c.req(
        win.xdg,
        xdg_surface::REQ_ACK_CONFIGURE,
        vec![Value::Uint(serial)],
    );
    let _ = w.comp.take_events();

    let buf = w.c.create(
        spb,
        wp_single_pixel_buffer_manager_v1::REQ_CREATE_U32_RGBA_BUFFER,
        &wl_buffer::INTERFACE,
        vec![
            Value::Uint(0x1100_0000), // R = 0x11
            Value::Uint(0x2200_0000), // G = 0x22
            Value::Uint(0x3300_0000), // B = 0x33
            Value::Uint(0xff00_0000), // A = 0xff
        ],
    );
    w.c.req(
        win.surf,
        wl_surface::REQ_ATTACH,
        vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
    );
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    let evs = w.pump();
    assert!(
        evs.iter().any(|e| e.id == buf && e.name == "release"),
        "single-pixel buffer must be released after commit"
    );
    let ui = w.comp.take_events();
    let frame = ui.iter().find_map(|e| match e {
        UiEvent::Commit {
            buffer: BufferUpdate::Attach(f),
            ..
        } => Some(f),
        _ => None,
    });
    let frame = frame.expect("1x1 frame");
    assert_eq!((frame.width, frame.height), (1, 1));
    assert_eq!(frame.data, vec![0x33, 0x22, 0x11, 0xff]);
}

#[test]
fn presentation_feedback_reports_clock_id_and_presented_on_frame_done() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let _out = w.bind(reg, &evs, "wl_output", 4);
    let pres = w.bind(reg, &evs, "wp_presentation", 1);
    let pres_evs = w.pump();
    assert!(
        pres_evs
            .iter()
            .any(|e| e.id == pres && e.name == "clock_id"),
        "wp_presentation must emit clock_id on bind"
    );
    let (win, _, _) = open_window(&mut w, reg, &evs);
    w.pump();

    let fb = w.c.alloc(&wp_presentation_feedback::INTERFACE);
    w.c.req(
        pres,
        wp_presentation::REQ_FEEDBACK,
        vec![Value::Object(win.surf), Value::NewId(fb)],
    );
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    w.pump();
    w.comp.frame_done(&mut w.srv.core, (1, win.surf), 42);
    let evs = w.pump();
    assert!(
        evs.iter().any(|e| e.id == fb && e.name == "sync_output"),
        "wp_presentation_feedback must emit sync_output"
    );
    assert!(
        evs.iter().any(|e| e.id == fb && e.name == "presented"),
        "wp_presentation_feedback must emit presented on frame_done"
    );

    // Updating output refresh to 240 Hz re-advertises wl_output.mode and updates presented refresh_ns.
    w.comp.set_output_refresh(&mut w.srv.core, 0);
    w.comp.set_output_refresh(&mut w.srv.core, 240_000);
    let mode_evs = w.pump();
    assert!(
        mode_evs
            .iter()
            .any(|e| { e.name == "mode" && e.args.get(3).is_some_and(|v| v.as_int() == 240_000) }),
        "set_output_refresh must re-emit wl_output.mode at 240_000 mHz"
    );
    let fb2 = w.c.alloc(&wp_presentation_feedback::INTERFACE);
    w.c.req(
        pres,
        wp_presentation::REQ_FEEDBACK,
        vec![Value::Object(win.surf), Value::NewId(fb2)],
    );
    w.c.req(win.surf, wl_surface::REQ_COMMIT, vec![]);
    w.pump();
    w.comp.frame_done(&mut w.srv.core, (1, win.surf), 50);
    let evs2 = w.pump();
    let presented = evs2
        .iter()
        .find(|e| e.id == fb2 && e.name == "presented")
        .expect("second presentation feedback must emit presented");
    assert_eq!(presented.args[3].as_uint(), 4_166_666);
}

#[test]
fn relative_pointer_and_pointer_constraints_lock_deliver_deltas_and_unlock() {
    let mut w = World::new();
    let (reg, evs) = w.setup();
    let seat_id = w.bind(reg, &evs, "wl_seat", 8);
    let ptr = w.c.create(
        seat_id,
        wl_seat::REQ_GET_POINTER,
        &wl_pointer::INTERFACE,
        vec![],
    );
    let rel_mgr = w.bind(reg, &evs, "zwp_relative_pointer_manager_v1", 1);
    let rel = w.c.create(
        rel_mgr,
        zwp_relative_pointer_manager_v1::REQ_GET_RELATIVE_POINTER,
        &zwp_relative_pointer_v1::INTERFACE,
        vec![Value::Object(ptr)],
    );
    let constraints = w.bind(reg, &evs, "zwp_pointer_constraints_v1", 1);
    let (win, _, _) = open_window(&mut w, reg, &evs);
    w.pump();
    let _ = w.comp.take_events();

    w.comp
        .pointer_enter(&mut w.srv.core, (1, win.surf), 10.0, 20.0);
    let locked = w.c.create(
        constraints,
        zwp_pointer_constraints_v1::REQ_LOCK_POINTER,
        &zwp_locked_pointer_v1::INTERFACE,
        vec![
            Value::Object(win.surf),
            Value::Object(ptr),
            Value::Object(0),
            Value::Uint(zwp_pointer_constraints_v1::LIFETIME_PERSISTENT),
        ],
    );
    let evs = w.pump();
    assert!(
        evs.iter().any(|e| e.id == locked && e.name == "locked"),
        "focused surface lock_pointer must emit locked"
    );
    let ui = w.comp.take_events();
    assert!(ui.iter().any(|e| matches!(
        e,
        UiEvent::PointerConstraint {
            surface,
            locked: true
        } if *surface == (1, win.surf)
    )));

    w.comp
        .pointer_relative_motion(&mut w.srv.core, 123_456, 5.5, -2.25, 5.5, -2.25);
    let evs = w.pump();
    let rel_ev = evs
        .iter()
        .find(|e| e.id == rel && e.name == "relative_motion")
        .expect("relative_motion event");
    assert_eq!(rel_ev.args[1].as_uint(), 123_456);
    assert!((rel_ev.args[2].as_f64() - 5.5).abs() < 0.01);
    assert!((rel_ev.args[3].as_f64() + 2.25).abs() < 0.01);

    w.comp.pointer_leave(&mut w.srv.core);
    let evs = w.pump();
    assert!(
        evs.iter().any(|e| e.id == locked && e.name == "unlocked"),
        "pointer_leave must emit unlocked"
    );
    let ui = w.comp.take_events();
    assert!(ui.iter().any(|e| matches!(
        e,
        UiEvent::PointerConstraint {
            surface,
            locked: false
        } if *surface == (1, win.surf)
    )));
}
