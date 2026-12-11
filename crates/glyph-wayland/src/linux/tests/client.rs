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
pub(super) struct Ev {
    pub id: u32,
    pub iface: &'static str,
    pub name: &'static str,
    pub args: Vec<Value>,
}

pub(super) struct Client {
    pub s: UnixStream,
    buf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
    pub ifaces: HashMap<u32, &'static Interface>,
    next: u32,
}

pub(super) fn find_iface(n: &str) -> &'static Interface {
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
