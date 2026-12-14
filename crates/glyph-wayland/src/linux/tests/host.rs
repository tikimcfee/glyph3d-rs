//! The public `WaylandHost` on its thread: socket lifecycle, wake-ups, rejected configurations and
//! what the registry advertises.
use super::client::*;
use crate::linux::proto::*;
use crate::linux::wire::*;
use crate::{WaylandCommand, WaylandConfig, WaylandEvent, WaylandHost};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

/// A private socket directory under the temp dir, removed on drop.
pub(super) struct Dir(pub PathBuf);
impl Dir {
    pub fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("glyph-wl-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Starts a host in `dir` whose wake callback signals the returned channel.
pub(super) fn start(dir: &Dir, name: &str) -> (WaylandHost, Receiver<()>) {
    let (tx, rx) = channel();
    let config = WaylandConfig {
        socket_name: Some(name.into()),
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
    (host, rx)
}

/// Bound on waiting for one wake-up: a stuck server fails the test instead of hanging it.
const WAKE_BOUND: Duration = Duration::from_secs(10);

/// Drains events, waiting on the wake channel between drains, until `done` holds for everything
/// drained so far. Returns all of it.
pub(super) fn wait_for(
    host: &WaylandHost,
    woke: &Receiver<()>,
    done: impl Fn(&[WaylandEvent]) -> bool,
) -> Vec<WaylandEvent> {
    let mut all = Vec::new();
    loop {
        all.extend(host.drain_events());
        if done(&all) {
            return all;
        }
        woke.recv_timeout(WAKE_BOUND)
            .unwrap_or_else(|_| panic!("no wake-up; events so far: {all:?}"));
    }
}

#[test]
fn host_thread_roundtrip_and_shutdown() {
    let dir = Dir::new("roundtrip");
    let (host, woke) = start(&dir, "wayland-hosttest");
    let path = host.socket_path().clone();
    assert_eq!(host.socket_name(), "wayland-hosttest");
    assert_eq!(path, dir.0.join("wayland-hosttest"));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut c = Client::new(UnixStream::connect(&path).unwrap());
    // registry -> sync roundtrip -> bind compositor -> create_surface -> destroy it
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
    let g = evs
        .iter()
        .find(|e| e.name == "global" && e.args[1].as_str() == "wl_compositor")
        .unwrap();
    let comp = c.alloc(&wl_compositor::INTERFACE);
    c.req(
        reg,
        wl_registry::REQ_BIND,
        vec![
            Value::Uint(g.args[0].as_uint()),
            Value::NewIdDyn {
                interface: "wl_compositor".into(),
                version: 6,
                id: comp,
            },
        ],
    );
    let surf = c.create(
        comp,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    c.req(surf, wl_surface::REQ_DESTROY, vec![]);
    // commands for unknown surfaces are harmless
    let nobody = crate::SurfaceKey {
        client: crate::ClientId(99),
        object_id: 99,
    };
    host.send(WaylandCommand::KeyboardFocus { surface: None });
    host.send(WaylandCommand::FrameDone {
        surface: nobody,
        time_ms: 1,
    });
    host.send(WaylandCommand::CloseToplevel { surface: nobody });
    drop(c);
    let evs = wait_for(&host, &woke, |e| {
        e.iter()
            .any(|e| matches!(e, WaylandEvent::ClientDisconnected { .. }))
    });
    // a bare surface is not a toplevel: only ClientConnected and ClientDisconnected reach the host
    assert_eq!(evs.len(), 2, "{evs:?}");
    assert!(matches!(
        evs[0],
        WaylandEvent::ClientConnected { pid, .. } if pid == Some(std::process::id())
    ));
    assert!(matches!(evs[1], WaylandEvent::ClientDisconnected { .. }));
    drop(host); // joins the thread
    assert!(!path.exists());
    assert!(!dir.0.join("wayland-hosttest.lock").exists());
}

#[test]
fn second_server_on_the_same_name_is_refused() {
    let dir = Dir::new("lock");
    let (host, _woke) = start(&dir, "taken");
    let again = WaylandHost::start_in(
        &dir.0,
        WaylandConfig {
            socket_name: Some("taken".into()),
            ..WaylandConfig::default()
        },
        Arc::new(|| {}),
    );
    assert!(again.is_err());
    // the refused server must not have removed the live socket
    assert!(host.socket_path().exists());
}

#[test]
fn rejected_configurations() {
    let dir = Dir::new("reject");
    let start =
        |config: WaylandConfig| WaylandHost::start_in(&dir.0, config, Arc::new(|| {})).err();
    let dmabuf = start(WaylandConfig {
        socket_name: Some("d".into()),
        advertise_dmabuf: true,
        ..WaylandConfig::default()
    });
    assert!(dmabuf.unwrap().contains("dmabuf"));
    for bad in ["", ".", "..", "a/b", "../escape", "nul\0"] {
        assert!(
            start(WaylandConfig {
                socket_name: Some(bad.into()),
                ..WaylandConfig::default()
            })
            .is_some(),
            "{bad:?}"
        );
    }
    assert!(!dir.0.join("d").exists());
}

#[test]
fn default_socket_name_and_registry_without_dmabuf() {
    let dir = Dir::new("registry");
    let host = WaylandHost::start_in(&dir.0, WaylandConfig::default(), Arc::new(|| {})).unwrap();
    assert_eq!(
        host.socket_name(),
        format!("glyph-stage-{}", std::process::id())
    );
    let mut c = Client::new(UnixStream::connect(host.socket_path()).unwrap());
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
    let globals: Vec<&str> = evs
        .iter()
        .filter(|e| e.id == reg && e.name == "global")
        .map(|e| e.args[1].as_str())
        .collect();
    assert!(
        globals.contains(&"wl_shm")
            && globals.contains(&"xdg_wm_base")
            && globals.contains(&"wl_seat"),
        "{globals:?}"
    );
    assert!(!globals.contains(&"zwp_linux_dmabuf_v1"), "{globals:?}");
    // wl_shm offers exactly the two formats ShmFormat can carry
    let g = evs
        .iter()
        .find(|e| e.name == "global" && e.args[1].as_str() == "wl_shm")
        .unwrap();
    let shm = c.alloc(&wl_shm::INTERFACE);
    c.req(
        reg,
        wl_registry::REQ_BIND,
        vec![
            Value::Uint(g.args[0].as_uint()),
            Value::NewIdDyn {
                interface: "wl_shm".into(),
                version: 1,
                id: shm,
            },
        ],
    );
    let cb = c.create(1, wl_display::REQ_SYNC, &wl_callback::INTERFACE, vec![]);
    let mut evs = Vec::new();
    while !evs.iter().any(|e: &Ev| e.id == cb && e.name == "done") {
        evs.extend(c.wait());
    }
    let formats: Vec<u32> = evs
        .iter()
        .filter(|e| e.id == shm && e.name == "format")
        .map(|e| e.args[0].as_uint())
        .collect();
    assert_eq!(
        formats,
        [crate::linux::shm::ARGB8888, crate::linux::shm::XRGB8888]
    );
}

#[test]
fn keyboard_leave_for_a_does_not_clobber_b_and_frame_callback_only_wakes_host() {
    let dir = Dir::new("leave-frame");
    let (host, woke) = start(&dir, "wayland-lf");
    let mut c = Client::new(UnixStream::connect(host.socket_path()).unwrap());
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
    let bind = |c: &mut Client, name: &str, ver: u32| -> u32 {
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
                    version: ver,
                    id,
                },
            ],
        );
        id
    };
    let comp = bind(&mut c, "wl_compositor", 6);
    let wm = bind(&mut c, "xdg_wm_base", 6);
    let seat = bind(&mut c, "wl_seat", 8);
    let kb = c.create(
        seat,
        wl_seat::REQ_GET_KEYBOARD,
        &wl_keyboard::INTERFACE,
        vec![],
    );

    let make_top = |c: &mut Client, title: &str| -> (u32, u32) {
        let s = c.create(
            comp,
            wl_compositor::REQ_CREATE_SURFACE,
            &wl_surface::INTERFACE,
            vec![],
        );
        let x = c.create(
            wm,
            xdg_wm_base::REQ_GET_XDG_SURFACE,
            &xdg_surface::INTERFACE,
            vec![Value::Object(s)],
        );
        let t = c.create(
            x,
            xdg_surface::REQ_GET_TOPLEVEL,
            &xdg_toplevel::INTERFACE,
            vec![],
        );
        c.req(
            t,
            xdg_toplevel::REQ_SET_TITLE,
            vec![Value::Str(Some(title.into()))],
        );
        c.req(
            x,
            xdg_surface::REQ_SET_WINDOW_GEOMETRY,
            vec![
                Value::Int(12),
                Value::Int(16),
                Value::Int(400),
                Value::Int(300),
            ],
        );
        c.req(s, wl_surface::REQ_COMMIT, vec![]);
        (s, x)
    };
    let (surf_a, _) = make_top(&mut c, "A");
    let (surf_b, _) = make_top(&mut c, "B");

    let host_evs = wait_for(&host, &woke, |es| {
        es.iter()
            .filter(|e| matches!(e, WaylandEvent::ToplevelNew { .. }))
            .count()
            == 2
    });
    assert!(
        host_evs.iter().any(|e| matches!(
            e,
            WaylandEvent::WindowGeometry {
                x: 12,
                y: 16,
                width: 400,
                height: 300,
                ..
            }
        )),
        "initial WindowGeometry must be forwarded: {host_evs:?}"
    );
    let keys: Vec<crate::SurfaceKey> = host_evs
        .iter()
        .filter_map(|e| match e {
            WaylandEvent::ToplevelNew { surface, .. } => Some(*surface),
            _ => None,
        })
        .collect();
    let (key_a, key_b) = (keys[0], keys[1]);

    // Simulate out-of-order focus handoff: B gains focus BEFORE A's KeyboardLeave arrives.
    host.send(WaylandCommand::KeyboardFocus {
        surface: Some(key_b),
    });
    host.send(WaylandCommand::KeyboardLeave { surface: key_a });
    // Wait until wl_keyboard.enter for B arrives (host eventfd and client socket are separate fds),
    // then do a sync roundtrip to prove A's KeyboardLeave did NOT follow with a leave for B.
    let mut cevs = Vec::new();
    while !cevs
        .iter()
        .any(|e: &Ev| e.id == kb && e.name == "enter" && e.args[1].as_uint() == surf_b)
    {
        cevs.extend(c.wait());
    }
    let sync = c.create(1, wl_display::REQ_SYNC, &wl_callback::INTERFACE, vec![]);
    while !cevs.iter().any(|e: &Ev| e.id == sync && e.name == "done") {
        cevs.extend(c.wait());
    }
    let left_b = cevs
        .iter()
        .any(|e| e.id == kb && e.name == "leave" && e.args[1].as_uint() == surf_b);
    assert!(!left_b, "A's KeyboardLeave must NOT strip focus from B");

    // Frame-callback-only commit (no buffer attach) must emit WaylandEvent::FrameRequested.
    let _fcb = c.create(
        surf_a,
        wl_surface::REQ_FRAME,
        &wl_callback::INTERFACE,
        vec![],
    );
    c.req(surf_a, wl_surface::REQ_COMMIT, vec![]);
    let fevs = wait_for(&host, &woke, |es| {
        es.iter()
            .any(|e| matches!(e, WaylandEvent::FrameRequested { surface } if *surface == key_a))
    });
    assert!(fevs
        .iter()
        .any(|e| matches!(e, WaylandEvent::FrameRequested { surface } if *surface == key_a)));
}

#[test]
fn client_connect_and_protocol_error_emit_lifecycle_events() {
    let dir = Dir::new("client-error");
    let (host, woke) = start(&dir, "wayland-err");
    let mut c = Client::new(UnixStream::connect(host.socket_path()).unwrap());
    let reg = c.create(
        1,
        wl_display::REQ_GET_REGISTRY,
        &wl_registry::INTERFACE,
        vec![],
    );
    let cb = c.create(1, wl_display::REQ_SYNC, &wl_callback::INTERFACE, vec![]);
    let mut cevs = Vec::new();
    while !cevs.iter().any(|e: &Ev| e.id == cb && e.name == "done") {
        cevs.extend(c.wait());
    }
    // Trigger a fatal protocol error by binding a nonexistent global id.
    let bad = c.alloc(&wl_compositor::INTERFACE);
    c.req(
        reg,
        wl_registry::REQ_BIND,
        vec![
            Value::Uint(999_999),
            Value::NewIdDyn {
                interface: "wl_compositor".into(),
                version: 1,
                id: bad,
            },
        ],
    );

    let evs = wait_for(&host, &woke, |es| {
        es.iter()
            .any(|e| matches!(e, WaylandEvent::ClientDisconnected { .. }))
    });
    let conn_idx = evs
        .iter()
        .position(|e| {
            matches!(
                e,
                WaylandEvent::ClientConnected { pid, .. } if *pid == Some(std::process::id())
            )
        })
        .unwrap_or_else(|| panic!("expected ClientConnected with peer pid: {evs:?}"));
    let err_idx = evs
        .iter()
        .position(|e| {
            matches!(
                e,
                WaylandEvent::ClientError { pid, reason, .. }
                    if *pid == Some(std::process::id()) && reason.contains("does not exist")
            )
        })
        .unwrap_or_else(|| panic!("expected ClientError with reason: {evs:?}"));
    let disc_idx = evs
        .iter()
        .position(|e| matches!(e, WaylandEvent::ClientDisconnected { .. }))
        .unwrap_or_else(|| panic!("expected ClientDisconnected: {evs:?}"));
    assert!(
        conn_idx < err_idx && err_idx < disc_idx,
        "expected Connected < Error < Disconnected, got {evs:?}"
    );
}
