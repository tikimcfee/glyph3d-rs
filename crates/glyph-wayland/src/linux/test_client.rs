//! A minimal Wayland client for the tests: encodes requests with the crate's own wire codec,
//! passes fds with `sendmsg`, and decodes events by tracking which interface each id has.
use crate::linux::proto::*;
use crate::linux::schema::{ArgType, Interface};
use crate::linux::sys::*;
use crate::linux::wire::*;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// One decoded event.
pub(crate) struct Ev {
    pub id: u32,
    pub iface: &'static str,
    pub name: &'static str,
    pub args: Vec<Value>,
}

pub(crate) struct Client {
    pub s: UnixStream,
    buf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
    pub ifaces: HashMap<u32, &'static Interface>,
    next: u32,
}

pub(crate) fn find_iface(n: &str) -> &'static Interface {
    crate::linux::schema::find(n).unwrap()
}

/// Bound on any blocking read in a test: a hung server fails the test instead of hanging it.
const READ_BOUND: Duration = Duration::from_secs(10);

impl Client {
    pub fn new(s: UnixStream) -> Self {
        s.set_read_timeout(Some(READ_BOUND)).unwrap();
        let mut ifaces = HashMap::new();
        ifaces.insert(1, &wl_display::INTERFACE);
        Self {
            s,
            buf: Vec::new(),
            fds: VecDeque::new(),
            ifaces,
            next: 2,
        }
    }
    pub fn alloc(&mut self, i: &'static Interface) -> u32 {
        let id = self.next;
        self.next += 1;
        self.ifaces.insert(id, i);
        id
    }
    pub fn req(&mut self, id: u32, op: u16, args: Vec<Value>) {
        let iface = self.ifaces[&id];
        let mut fds = Vec::new();
        let bytes = encode(id, op, iface.requests[op as usize].args, args, &mut fds).unwrap();
        if fds.is_empty() {
            self.s.write_all(&bytes).unwrap();
            return;
        }
        let raw: Vec<i32> = fds.iter().map(AsRawFd::as_raw_fd).collect();
        let mut ctl = [0u64; 16];
        let base = ctl.as_mut_ptr().cast::<u8>();
        // SAFETY: `ctl` is 128 bytes, 8-aligned; the header plus at most a few 4-byte fds fit.
        unsafe {
            std::ptr::write(
                base.cast::<cmsghdr>(),
                cmsghdr {
                    len: cmsg_len(raw.len() * 4),
                    level: SOL_SOCKET,
                    kind: SCM_RIGHTS,
                },
            );
            std::ptr::copy_nonoverlapping(
                raw.as_ptr().cast::<u8>(),
                base.add(cmsg_len(0)),
                raw.len() * 4,
            );
        }
        let mut iov = iovec {
            base: bytes.as_ptr() as *mut _,
            len: bytes.len(),
        };
        let msg = msghdr {
            name: std::ptr::null_mut(),
            namelen: 0,
            iov: &mut iov,
            iovlen: 1,
            control: ctl.as_mut_ptr().cast(),
            controllen: cmsg_space(raw.len() * 4),
            flags: 0,
        };
        // SAFETY: `msg` points at live `iov`/`ctl` buffers for the duration of the call.
        assert!(unsafe { sendmsg(self.s.as_raw_fd(), &msg, 0) } > 0);
    }
    /// Creates an object of `i` through request `op` of `parent` with the new id first.
    pub fn create(&mut self, parent: u32, op: u16, i: &'static Interface, rest: Vec<Value>) -> u32 {
        let id = self.alloc(i);
        let mut a = vec![Value::NewId(id)];
        a.extend(rest);
        self.req(parent, op, a);
        id
    }
    /// One `recvmsg`; `flags` decides whether it blocks. Returns the byte count (<= 0: nothing).
    fn recv(&mut self, flags: i32) -> isize {
        let mut tmp = [0u8; 8192];
        let mut ctl = [0u64; 16];
        let mut iov = iovec {
            base: tmp.as_mut_ptr().cast(),
            len: tmp.len(),
        };
        let mut msg = msghdr {
            name: std::ptr::null_mut(),
            namelen: 0,
            iov: &mut iov,
            iovlen: 1,
            control: ctl.as_mut_ptr().cast(),
            controllen: std::mem::size_of_val(&ctl),
            flags: 0,
        };
        // SAFETY: `msg` points at live `iov`/`ctl` buffers for the duration of the call.
        let n = unsafe { recvmsg(self.s.as_raw_fd(), &mut msg, flags | MSG_CMSG_CLOEXEC) };
        if n <= 0 {
            return n;
        }
        let hdr = std::mem::size_of::<cmsghdr>();
        if msg.controllen >= hdr {
            // SAFETY: the kernel wrote at least one header into `ctl` (controllen >= its size).
            let h = unsafe { std::ptr::read_unaligned(ctl.as_ptr().cast::<cmsghdr>()) };
            if h.level == SOL_SOCKET && h.kind == SCM_RIGHTS {
                for i in 0..(h.len - cmsg_len(0)) / 4 {
                    // SAFETY: SCM_RIGHTS data is `h.len - cmsg_len(0)` bytes of fds inside `ctl`.
                    let fd = unsafe {
                        std::ptr::read_unaligned(
                            ctl.as_ptr()
                                .cast::<u8>()
                                .add(cmsg_len(0) + i * 4)
                                .cast::<i32>(),
                        )
                    };
                    // SAFETY: the kernel just installed `fd` in this process for us; we own it.
                    self.fds.push_back(unsafe { OwnedFd::from_raw_fd(fd) });
                }
            }
        }
        self.buf.extend_from_slice(&tmp[..n.unsigned_abs()]);
        n
    }
    /// Blocks until the server sends something (bounded by `READ_BOUND`), then decodes all of it.
    pub fn wait(&mut self) -> Vec<Ev> {
        assert!(
            self.recv(0) > 0,
            "server closed the connection or sent nothing"
        );
        self.events()
    }
    /// Reads whatever the server has sent without blocking.
    pub fn events(&mut self) -> Vec<Ev> {
        while self.recv(MSG_DONTWAIT) > 0 {}
        let mut out = Vec::new();
        while let Some((id, op, size)) = peek_header(&self.buf) {
            if self.buf.len() < size {
                break;
            }
            let iface = self.ifaces[&id];
            let m = &iface.events[op as usize];
            let args = decode_args(&self.buf[8..size], m.args, &mut self.fds).unwrap();
            for (t, v) in m.args.iter().zip(args.iter()) {
                if let (ArgType::NewId(i), Value::NewId(n)) = (t, v) {
                    self.ifaces.insert(*n, find_iface(i));
                }
            }
            out.push(Ev {
                id,
                iface: iface.name,
                name: m.name,
                args,
            });
            self.buf.drain(..size);
        }
        out
    }
}

/// What an [`ShmClient`] saw from the compositor, decoded from the protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientEvent {
    /// `xdg_toplevel.configure` + `xdg_surface.configure`: the size to draw (`0` = client's
    /// choice), whether the window is activated, and the serial to ack.
    Configure {
        width: i32,
        height: i32,
        activated: bool,
        serial: u32,
    },
    /// `wl_keyboard.enter` on this client's toplevel.
    KeyboardEnter,
    /// `wl_keyboard.leave`.
    KeyboardLeave,
    /// `wl_keyboard.key` (evdev code, no `+8`).
    Key { key: u32, pressed: bool },
    /// `wl_pointer.enter` with its serial (for `set_cursor`).
    PointerEnter { serial: u32 },
    /// `wl_pointer.button` (Linux `BTN_*`).
    PointerButton { button: u32, pressed: bool },
    /// `wl_data_device.selection` with an offer of these MIME types (empty: cleared).
    Selection { mime_types: Vec<String> },
    /// `xdg_toplevel.close`.
    Close,
    /// `wl_buffer.release` for a committed frame.
    BufferReleased,
}

/// A real `wl_shm` Wayland client with one `xdg_toplevel`, speaking the crate's own wire codec
/// over the compositor's Unix socket. For integration tests of hosts built on this crate.
pub struct ShmClient {
    c: Client,
    comp: u32,
    shm: u32,
    wm: u32,
    pointer: u32,
    surface: u32,
    xdg: u32,
    top: u32,
    data_device: u32,
    /// Toplevel configure awaiting its `xdg_surface.configure` serial.
    top_pending: (i32, i32, bool),
    /// Offers announced by `wl_data_device.data_offer`, with their MIME types.
    offers: HashMap<u32, Vec<String>>,
    buffers: Vec<u32>,
    cursor: Option<u32>,
}

fn memfd(data: &[u8]) -> OwnedFd {
    // SAFETY: a NUL-terminated name literal and valid flags; the result is checked below.
    let fd = unsafe { memfd_create(c"glyph-wl-client".as_ptr(), MFD_CLOEXEC) };
    assert!(fd >= 0, "memfd_create failed");
    // SAFETY: memfd_create returned a fresh fd that nothing else owns.
    let mut f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    f.write_all(data).expect("write memfd");
    f.into()
}

impl ShmClient {
    /// Connect to the compositor socket at `path`, bind the globals, and create a toplevel titled
    /// `title` (initial empty commit sent; wait for [`ClientEvent::Configure`] next).
    ///
    /// # Panics
    /// When the socket cannot be reached or a global is missing (a test failure).
    #[must_use]
    pub fn connect(path: &std::path::Path, title: &str, app_id: &str) -> Self {
        let mut c = Client::new(UnixStream::connect(path).expect("connect wayland socket"));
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
        let bind = |c: &mut Client, name: &str, version: u32| {
            let g = evs
                .iter()
                .find(|e| e.name == "global" && e.args[1].as_str() == name)
                .unwrap_or_else(|| panic!("global {name} not advertised"));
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
        let comp = bind(&mut c, "wl_compositor", 6);
        let shm = bind(&mut c, "wl_shm", 1);
        let wm = bind(&mut c, "xdg_wm_base", 6);
        let seat = bind(&mut c, "wl_seat", 8);
        let ddm = bind(&mut c, "wl_data_device_manager", 3);
        let _kb = c.create(
            seat,
            wl_seat::REQ_GET_KEYBOARD,
            &wl_keyboard::INTERFACE,
            vec![],
        );
        let pointer = c.create(
            seat,
            wl_seat::REQ_GET_POINTER,
            &wl_pointer::INTERFACE,
            vec![],
        );
        let data_device = c.create(
            ddm,
            wl_data_device_manager::REQ_GET_DATA_DEVICE,
            &wl_data_device::INTERFACE,
            vec![Value::Object(seat)],
        );
        let surface = c.create(
            comp,
            wl_compositor::REQ_CREATE_SURFACE,
            &wl_surface::INTERFACE,
            vec![],
        );
        let xdg = c.create(
            wm,
            xdg_wm_base::REQ_GET_XDG_SURFACE,
            &xdg_surface::INTERFACE,
            vec![Value::Object(surface)],
        );
        let top = c.create(
            xdg,
            xdg_surface::REQ_GET_TOPLEVEL,
            &xdg_toplevel::INTERFACE,
            vec![],
        );
        c.req(
            top,
            xdg_toplevel::REQ_SET_TITLE,
            vec![Value::Str(Some(title.into()))],
        );
        c.req(
            top,
            xdg_toplevel::REQ_SET_APP_ID,
            vec![Value::Str(Some(app_id.into()))],
        );
        c.req(surface, wl_surface::REQ_COMMIT, vec![]);
        Self {
            c,
            comp,
            shm,
            wm,
            pointer,
            surface,
            xdg,
            top,
            data_device,
            top_pending: (0, 0, false),
            offers: HashMap::new(),
            buffers: Vec::new(),
            cursor: None,
        }
    }

    /// Block (bounded by the client's read timeout) until the compositor sends something, and
    /// return what it means to this client. `xdg_wm_base.ping` is answered here.
    ///
    /// # Panics
    /// When the compositor closed the connection or sent nothing in time.
    pub fn next_events(&mut self) -> Vec<ClientEvent> {
        let raw = self.c.wait();
        self.translate(raw)
    }

    /// Block until `done` holds for everything received so far; returns all of it.
    pub fn wait_for(&mut self, done: impl Fn(&[ClientEvent]) -> bool) -> Vec<ClientEvent> {
        let mut all = self.translate_pending();
        while !done(&all) {
            all.extend(self.next_events());
        }
        all
    }

    fn translate_pending(&mut self) -> Vec<ClientEvent> {
        let raw = self.c.events();
        self.translate(raw)
    }

    fn translate(&mut self, raw: Vec<Ev>) -> Vec<ClientEvent> {
        let mut out = Vec::new();
        for e in raw {
            match (e.iface, e.name) {
                ("xdg_wm_base", "ping") => {
                    let serial = e.args[0].as_uint();
                    self.c
                        .req(self.wm, xdg_wm_base::REQ_PONG, vec![Value::Uint(serial)]);
                }
                ("xdg_toplevel", "configure") if e.id == self.top => {
                    // States are a u32 array; 4 = activated.
                    let activated = e.args[2]
                        .as_bytes()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|s| u32::from_le_bytes(*s) == 4);
                    self.top_pending = (e.args[0].as_int(), e.args[1].as_int(), activated);
                }
                ("xdg_surface", "configure") if e.id == self.xdg => {
                    let (width, height, activated) = self.top_pending;
                    out.push(ClientEvent::Configure {
                        width,
                        height,
                        activated,
                        serial: e.args[0].as_uint(),
                    });
                }
                ("xdg_toplevel", "close") if e.id == self.top => out.push(ClientEvent::Close),
                ("wl_keyboard", "enter") if e.args[1].as_uint() == self.surface => {
                    out.push(ClientEvent::KeyboardEnter);
                }
                ("wl_keyboard", "leave") if e.args[1].as_uint() == self.surface => {
                    out.push(ClientEvent::KeyboardLeave);
                }
                ("wl_keyboard", "key") => out.push(ClientEvent::Key {
                    key: e.args[2].as_uint(),
                    pressed: e.args[3].as_uint() == 1,
                }),
                ("wl_pointer", "enter") => out.push(ClientEvent::PointerEnter {
                    serial: e.args[0].as_uint(),
                }),
                ("wl_pointer", "button") => out.push(ClientEvent::PointerButton {
                    button: e.args[2].as_uint(),
                    pressed: e.args[3].as_uint() == 1,
                }),
                ("wl_data_device", "data_offer") if e.id == self.data_device => {
                    self.offers.insert(e.args[0].as_uint(), Vec::new());
                }
                ("wl_data_offer", "offer") => {
                    if let Some(m) = self.offers.get_mut(&e.id) {
                        m.push(e.args[0].as_str().to_owned());
                    }
                }
                ("wl_data_device", "selection") if e.id == self.data_device => {
                    let id = e.args[0].as_uint();
                    let mime_types = self.offers.get(&id).cloned().unwrap_or_default();
                    out.push(ClientEvent::Selection { mime_types });
                }
                ("wl_buffer", "release") => {
                    if let Some(pos) = self.buffers.iter().position(|b| *b == e.id) {
                        let b = self.buffers.remove(pos);
                        self.c.req(b, wl_buffer::REQ_DESTROY, vec![]);
                        if Some(b) != self.cursor {
                            out.push(ClientEvent::BufferReleased);
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Ack configure `serial`.
    pub fn ack_configure(&mut self, serial: u32) {
        self.c.req(
            self.xdg,
            xdg_surface::REQ_ACK_CONFIGURE,
            vec![Value::Uint(serial)],
        );
    }

    fn buffer(&mut self, width: i32, height: i32, pixels: &[u8]) -> u32 {
        let stride = width * 4;
        assert_eq!(
            pixels.len(),
            (stride * height) as usize,
            "pixels must be width*height*4"
        );
        let pool = self.c.create(
            self.shm,
            wl_shm::REQ_CREATE_POOL,
            &wl_shm_pool::INTERFACE,
            vec![Value::Fd(memfd(pixels)), Value::Int(stride * height)],
        );
        let buffer = self.c.create(
            pool,
            wl_shm_pool::REQ_CREATE_BUFFER,
            &wl_buffer::INTERFACE,
            vec![
                Value::Int(0),
                Value::Int(width),
                Value::Int(height),
                Value::Int(stride),
                // WL_SHM_FORMAT_XRGB8888
                Value::Uint(1),
            ],
        );
        // The buffer keeps the pool's memory alive.
        self.c.req(pool, wl_shm_pool::REQ_DESTROY, vec![]);
        self.buffers.push(buffer);
        buffer
    }

    /// Attach a new `width x height` XRGB8888 buffer holding `pixels` (tightly packed rows),
    /// `wl_surface.damage_buffer` each of `damage` (`x, y, w, h`; none = no damage request),
    /// request a frame callback, and commit.
    pub fn commit_frame(
        &mut self,
        width: i32,
        height: i32,
        pixels: &[u8],
        damage: &[(i32, i32, i32, i32)],
    ) {
        let buffer = self.buffer(width, height, pixels);
        let s = self.surface;
        self.c.req(
            s,
            wl_surface::REQ_ATTACH,
            vec![Value::Object(buffer), Value::Int(0), Value::Int(0)],
        );
        for &(x, y, w, h) in damage {
            self.c.req(
                s,
                wl_surface::REQ_DAMAGE_BUFFER,
                vec![Value::Int(x), Value::Int(y), Value::Int(w), Value::Int(h)],
            );
        }
        let _cb = self
            .c
            .create(s, wl_surface::REQ_FRAME, &wl_callback::INTERFACE, vec![]);
        self.c.req(s, wl_surface::REQ_COMMIT, vec![]);
    }

    /// `wl_pointer.set_cursor` (`enter_serial` from [`ClientEvent::PointerEnter`]) to a new
    /// surface holding a `width x height` XRGB8888 image, committed first; `None` hides it.
    pub fn set_cursor(
        &mut self,
        enter_serial: u32,
        image: Option<(i32, i32, &[u8])>,
        hotspot: (i32, i32),
    ) {
        let surface = match image {
            None => 0,
            Some((w, h, px)) => {
                let cs = self.c.create(
                    self.comp,
                    wl_compositor::REQ_CREATE_SURFACE,
                    &wl_surface::INTERFACE,
                    vec![],
                );
                let buffer = self.buffer(w, h, px);
                self.cursor = Some(buffer);
                self.c.req(
                    cs,
                    wl_surface::REQ_ATTACH,
                    vec![Value::Object(buffer), Value::Int(0), Value::Int(0)],
                );
                self.c.req(cs, wl_surface::REQ_COMMIT, vec![]);
                cs
            }
        };
        self.c.req(
            self.pointer,
            wl_pointer::REQ_SET_CURSOR,
            vec![
                Value::Uint(enter_serial),
                Value::Object(surface),
                Value::Int(hotspot.0),
                Value::Int(hotspot.1),
            ],
        );
    }

    /// The `wl_display` round trip: everything sent so far was processed when this returns.
    pub fn roundtrip(&mut self) -> Vec<ClientEvent> {
        let cb = self
            .c
            .create(1, wl_display::REQ_SYNC, &wl_callback::INTERFACE, vec![]);
        let mut raw = Vec::new();
        loop {
            let got = self.c.wait();
            let done = got.iter().any(|e| e.id == cb && e.name == "done");
            raw.extend(got);
            if done {
                return self.translate(raw);
            }
        }
    }
}
