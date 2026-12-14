//! End to end over the real Unix socket: a client thread speaks the protocol to
//! `WaylandHost::socket_path()`, commits a 16x16 XRGB8888 `wl_shm` buffer from a memfd pool, and
//! the host side sees `ToplevelNew` + `CommitShm` with those exact pixels, then drives the window
//! with `ConfigureToplevel`, `FrameDone` and `CloseToplevel`.
use super::client::*;
use super::host::{start, wait_for, Dir};
use crate::linux::compositor::xdg;
use crate::linux::proto::*;
use crate::linux::sys;
use crate::linux::wire::*;
use crate::{ShmFormat, SurfaceKey, WaylandCommand, WaylandEvent};
use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::channel;

const W: u32 = 16;
const H: u32 = 16;

/// XRGB8888 little-endian rows: B = 16x, G = 16y, R = 0x80, X = 0xff.
fn pattern() -> Vec<u8> {
    (0..H)
        .flat_map(|y| (0..W).flat_map(move |x| [(x * 16) as u8, (y * 16) as u8, 0x80, 0xff]))
        .collect()
}

fn memfd(data: &[u8]) -> OwnedFd {
    // SAFETY: a NUL-terminated name literal and valid flags; the result is checked below.
    let fd = unsafe { sys::memfd_create(c"glyph-wl-e2e".as_ptr(), sys::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: memfd_create returned a fresh fd that nothing else owns.
    let mut f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    f.write_all(data).unwrap();
    f.into()
}

/// What the client thread saw after its first frame went out.
#[derive(Debug, Default)]
struct Seen {
    frame_done: Option<u32>,
    configure: Option<(i32, i32, Vec<u32>)>,
    closed: bool,
}

/// The client: a toplevel with one buffer. Signals `committed` once the buffer was released,
/// then records what the host does to it until the close request, and disconnects.
fn client(path: std::path::PathBuf, committed: std::sync::mpsc::Sender<()>) -> Seen {
    let mut c = Client::new(UnixStream::connect(path).unwrap());
    let reg = c.create(
        1,
        wl_display::REQ_GET_REGISTRY,
        &wl_registry::INTERFACE,
        vec![],
    );
    let cb = c.create(1, wl_display::REQ_SYNC, &wl_callback::INTERFACE, vec![]);
    let mut evs = Vec::new();
    while !evs.iter().any(|e: &Ev| e.id == cb && e.name == "done") {
        evs.extend(c.wait());
    }
    let mut bind = |name: &str, version: u32| {
        let g = evs
            .iter()
            .find(|e| e.name == "global" && e.args[1].as_str() == name)
            .unwrap();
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
        id
    };
    let comp = bind("wl_compositor", 6);
    let shm = bind("wl_shm", 1);
    let wm = bind("xdg_wm_base", 6);
    let surf = c.create(
        comp,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let xs = c.create(
        wm,
        xdg_wm_base::REQ_GET_XDG_SURFACE,
        &xdg_surface::INTERFACE,
        vec![Value::Object(surf)],
    );
    let top = c.create(
        xs,
        xdg_surface::REQ_GET_TOPLEVEL,
        &xdg_toplevel::INTERFACE,
        vec![],
    );
    c.req(
        top,
        xdg_toplevel::REQ_SET_TITLE,
        vec![Value::Str(Some("e2e window".into()))],
    );
    c.req(
        top,
        xdg_toplevel::REQ_SET_APP_ID,
        vec![Value::Str(Some("org.glyph.e2e".into()))],
    );
    c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    // initial configure, then ack it
    let serial = loop {
        if let Some(e) = c
            .wait()
            .into_iter()
            .find(|e| e.id == xs && e.name == "configure")
        {
            break e.args[0].as_uint();
        }
    };
    c.req(
        xs,
        xdg_surface::REQ_ACK_CONFIGURE,
        vec![Value::Uint(serial)],
    );
    let size = (W * H * 4) as i32;
    let pool = c.create(
        shm,
        wl_shm::REQ_CREATE_POOL,
        &wl_shm_pool::INTERFACE,
        vec![Value::Fd(memfd(&pattern())), Value::Int(size)],
    );
    let buf = c.create(
        pool,
        wl_shm_pool::REQ_CREATE_BUFFER,
        &wl_buffer::INTERFACE,
        vec![
            Value::Int(0),
            Value::Int(W as i32),
            Value::Int(H as i32),
            Value::Int((W * 4) as i32),
            Value::Uint(crate::linux::shm::XRGB8888),
        ],
    );
    c.req(
        surf,
        wl_surface::REQ_ATTACH,
        vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
    );
    c.req(
        surf,
        wl_surface::REQ_DAMAGE_BUFFER,
        vec![
            Value::Int(0),
            Value::Int(0),
            Value::Int(W as i32),
            Value::Int(H as i32),
        ],
    );
    let frame_cb = c.create(surf, wl_surface::REQ_FRAME, &wl_callback::INTERFACE, vec![]);
    c.req(surf, wl_surface::REQ_COMMIT, vec![]);
    while !c.wait().iter().any(|e| e.id == buf && e.name == "release") {}
    committed.send(()).unwrap();
    let mut seen = Seen::default();
    while !seen.closed {
        for e in c.wait() {
            match (e.iface, e.name) {
                ("wl_callback", "done") if e.id == frame_cb => {
                    seen.frame_done = Some(e.args[0].as_uint())
                }
                ("xdg_toplevel", "configure") => {
                    let states = e.args[2]
                        .as_bytes()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| u32::from_ne_bytes(*b))
                        .collect();
                    seen.configure = Some((e.args[0].as_int(), e.args[1].as_int(), states));
                }
                ("xdg_surface", "configure") => c.req(
                    xs,
                    xdg_surface::REQ_ACK_CONFIGURE,
                    vec![e.args[0].clone_uint()],
                ),
                ("xdg_toplevel", "close") => seen.closed = true,
                _ => {}
            }
        }
    }
    c.req(top, xdg_toplevel::REQ_DESTROY, vec![]);
    seen
}

trait CloneUint {
    fn clone_uint(&self) -> Value;
}
impl CloneUint for Value {
    fn clone_uint(&self) -> Value {
        Value::Uint(self.as_uint())
    }
}

#[test]
fn client_thread_commits_shm_and_host_drives_the_window() {
    let dir = Dir::new("e2e");
    let (host, woke) = start(&dir, "e2e");
    let (committed_tx, committed) = channel();
    let path = host.socket_path().clone();
    let client = std::thread::spawn(move || client(path, committed_tx));
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::CommitShm { .. }))
            && e.iter().any(|e| matches!(e, WaylandEvent::Mapped { .. }))
    });
    // announced once, at the first commit, with what the client set before it
    let (surface, title, app_id) = evs
        .iter()
        .find_map(|e| match e {
            WaylandEvent::ToplevelNew {
                surface,
                title,
                app_id,
            } => Some((*surface, title.clone(), app_id.clone())),
            _ => None,
        })
        .expect("ToplevelNew");
    assert_eq!(
        (title.as_str(), app_id.as_str()),
        ("e2e window", "org.glyph.e2e")
    );
    let frame = evs
        .iter()
        .find_map(|e| match e {
            WaylandEvent::CommitShm { surface: s, frame } if *s == surface => Some(frame),
            _ => None,
        })
        .expect("CommitShm");
    assert_eq!(
        (frame.width, frame.height, frame.stride, frame.format),
        (W, H, W * 4, ShmFormat::Xrgb8888)
    );
    assert_eq!(
        frame.data,
        pattern(),
        "the host sees the client's exact pixels"
    );
    let order: Vec<&str> = evs
        .iter()
        .map(|e| match e {
            WaylandEvent::ClientConnected { .. } => "connected",
            WaylandEvent::ToplevelNew { .. } => "new",
            WaylandEvent::AckConfigure { .. } => "ack",
            WaylandEvent::CommitShm { .. } => "commit",
            WaylandEvent::Mapped { .. } => "mapped",
            _ => "other",
        })
        .collect();
    assert_eq!(order, ["connected", "new", "ack", "commit", "mapped"]);
    // the buffer came back to the client before the host does anything else
    committed
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("wl_buffer.release");
    host.send(WaylandCommand::FrameDone {
        surface,
        time_ms: 4242,
    });
    host.send(WaylandCommand::ConfigureToplevel {
        surface,
        width: 800,
        height: 600,
        activated: true,
        maximized: false,
        fullscreen: false,
        resizing: false,
    });
    host.send(WaylandCommand::CloseToplevel { surface });
    let seen = client.join().unwrap();
    assert_eq!(seen.frame_done, Some(4242));
    assert_eq!(seen.configure, Some((800, 600, vec![xdg::STATE_ACTIVATED])));
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::ClientDisconnected { .. }))
    });
    let closed: Vec<SurfaceKey> = evs
        .iter()
        .filter_map(|e| match e {
            WaylandEvent::ToplevelClosed { surface } => Some(*surface),
            _ => None,
        })
        .collect();
    assert_eq!(closed, [surface], "{evs:?}");
    assert!(evs
        .iter()
        .any(|e| matches!(e, WaylandEvent::Unmapped { surface: s } if *s == surface)));
    assert!(
        matches!(evs.last(), Some(WaylandEvent::ClientDisconnected { client }) if *client == surface.client)
    );
}
