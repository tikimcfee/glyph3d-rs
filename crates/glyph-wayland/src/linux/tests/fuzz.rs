//! Fuzzing the nested Wayland server in process: a hostile client's bytes go through the real
//! socket, `Core` (wire decoding, object map, dispatch) and the `Compositor`, while a simulated
//! host drives the same compositor calls `host.rs` makes (focus, pointer, keys, configure,
//! frame and buffer completion). Every input runs in a fresh client of a long-lived server, so
//! what one client leaves behind after it is gone is checked too.
//!
//! A deterministic xorshift drives everything; the seed is printed. Three input shapes:
//! schema-aware request sequences (valid signatures, hostile values, real fds), the same
//! sequences mutated as bytes (flip, truncate, splice, repeat, size word), and pure random bytes
//! after a valid registry prologue.
//!
//! What a run reports, per distinct site: panics that escape to the server thread (those kill
//! it), panics `Core::dispatch` caught (a client cut off with "internal server error", its
//! handler state possibly half-updated), inputs over the time budget, inputs whose peak
//! allocation passed the bound, and compositor state still held for a client after it left.
//!
//! The test fails on any of those but the time budget (`WL_FUZZ_REPORT_ONLY=1` prints them all
//! and passes, for a hunt that should list everything).
//!
//! `WL_FUZZ_ITERS` sets the number of inputs (default 4000, about a second in a debug build:
//! enough that each of the eleven overflow sites this pass found is reached), `WL_FUZZ_SEED`
//! the seed. Run long
//! campaigns in release:
//! `WL_FUZZ_ITERS=200000 cargo test --release -p glyph-wayland --lib fuzz_ -- --nocapture --test-threads=1`
use crate::linux::compositor::{BufferUpdate, Compositor, OutputInfo, UiEvent};
use crate::linux::core::ClientId;
use crate::linux::proto::*;
use crate::linux::schema::{find, ArgType, Interface};
use crate::linux::server::Server;
use crate::linux::sys::*;
use crate::linux::wire::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---- counting allocator (per thread: each test drives its server on its own thread, and a
// count shared by the binary's threads took in whatever the tests beside it allocated) ----

pub(super) struct Counting;
thread_local! {
    static CUR: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static PEAK: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}
/// Adds to this thread's live bytes (it can go below zero: memory is freed on any thread).
fn note(delta: isize) {
    // Not while the thread's locals are being torn down.
    let _ = CUR.try_with(|cur| {
        let now = cur.get() + delta;
        cur.set(now);
        let _ = PEAK.try_with(|peak| {
            if now > peak.get() {
                peak.set(now);
            }
        });
    });
}
// SAFETY: forwards every call to `System` unchanged; the counters are side bookkeeping only.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            note(l.size() as isize);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            note(l.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(p, l) };
        note(-(l.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            note(new as isize - l.size() as isize);
        }
        q
    }
}
#[global_allocator]
static ALLOC: Counting = Counting;

/// Marks this thread's live bytes as zero and its peak with them; [`alloc_peak`] then says how
/// far above the mark the thread went.
pub(super) fn alloc_mark() -> usize {
    CUR.with(|cur| cur.set(0));
    PEAK.with(|peak| peak.set(0));
    0
}
pub(super) fn alloc_peak() -> usize {
    PEAK.with(|peak| peak.get().max(0) as usize)
}

// ---- deterministic PRNG ----

pub(super) struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
    pub fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }
    fn int(&mut self) -> i32 {
        match self.below(12) {
            0 => 0,
            1 => 1,
            2 => -1,
            3 => i32::MAX,
            4 => i32::MIN,
            5 => self.below(64) as i32,
            6 => self.below(5000) as i32 - 100,
            7 => 1 << self.below(31),
            8 => -(self.below(5000) as i32),
            9 => i32::MAX - self.below(4) as i32,
            10 => i32::MIN + self.below(4) as i32,
            _ => self.next() as i32,
        }
    }
    fn uint(&mut self) -> u32 {
        match self.below(6) {
            0..=2 => self.below(16) as u32,
            3 => u32::MAX - self.below(2) as u32,
            4 => self.below(70_000) as u32,
            _ => self.next() as u32,
        }
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

// ---- panic capture ----

thread_local! {
    static FUZZING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PANICS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}
static HOOK: std::sync::Once = std::sync::Once::new();

/// Installs (once) a hook that records the location and message of every panic on a fuzzing
/// thread, including those `Core::dispatch` catches, and stays quiet about them.
pub(super) fn install_panic_recorder() {
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if FUZZING.with(|f| f.get()) {
                let loc = info
                    .location()
                    .map(|l| format!("{}:{}", l.file(), l.line()))
                    .unwrap_or_default();
                let msg = info
                    .payload()
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| info.payload().downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                let msg: String = msg.chars().take(160).collect();
                PANICS.with(|p| p.borrow_mut().push(format!("{loc}: {msg}")));
            } else {
                prev(info);
            }
        }));
    });
}
pub(super) fn set_fuzzing(on: bool) {
    FUZZING.with(|f| f.set(on));
}
pub(super) fn take_panics() -> Vec<String> {
    PANICS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

// ---- fds ----

pub(super) fn memfd(len: u64, fill: Option<&[u8]>) -> OwnedFd {
    // SAFETY: a NUL-terminated name literal and valid flags; checked below.
    let fd = unsafe { memfd_create(c"fuzz".as_ptr(), MFD_CLOEXEC) };
    assert!(fd >= 0, "memfd_create");
    // SAFETY: memfd_create returned a fresh fd that nothing else owns.
    let mut f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    if let Some(b) = fill {
        f.write_all(b).unwrap();
    }
    f.set_len(len).unwrap();
    f.into()
}
fn pipe_pair() -> (OwnedFd, OwnedFd) {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a live 2-element array, as pipe2 needs.
    assert_eq!(unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) }, 0);
    // SAFETY: pipe2 returned two fresh fds that nothing else owns.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

/// Sends `bytes` with `fds` attached (one `sendmsg`; at most 28 fds). Returns bytes sent, or 0
/// when the socket would block.
pub(super) fn send_with_fds(s: &UnixStream, bytes: &[u8], fds: &[OwnedFd]) -> usize {
    let raw: Vec<i32> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    let mut ctl = [0u64; 32];
    let base = ctl.as_mut_ptr().cast::<u8>();
    let mut iov = iovec {
        base: bytes.as_ptr() as *mut _,
        len: bytes.len(),
    };
    let mut msg = msghdr {
        name: std::ptr::null_mut(),
        namelen: 0,
        iov: &mut iov,
        iovlen: 1,
        control: std::ptr::null_mut(),
        controllen: 0,
        flags: 0,
    };
    if !raw.is_empty() {
        assert!(raw.len() <= 28);
        // SAFETY: `ctl` is 256 bytes, 8-aligned; a header plus at most 28 4-byte fds fit.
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
        msg.control = ctl.as_mut_ptr().cast();
        msg.controllen = cmsg_space(raw.len() * 4);
    }
    // SAFETY: `msg` points at live `iov`/`ctl` buffers for the duration of the call.
    let n = unsafe { sendmsg(s.as_raw_fd(), &msg, MSG_DONTWAIT | MSG_NOSIGNAL) };
    if n < 0 {
        0
    } else {
        n as usize
    }
}

// ---- the world: one server, one compositor, many clients over time ----

/// The globals `Compositor::new` (+ `enable_dmabuf`) registers, in registration order (name = index + 1).
pub(super) const GLOBALS: [(&str, u32); 17] = [
    ("wl_compositor", 6),
    ("wl_subcompositor", 1),
    ("wl_shm", 1),
    ("xdg_wm_base", 6),
    ("wl_seat", 8),
    ("wl_output", 4),
    ("wl_data_device_manager", 3),
    ("zwp_primary_selection_device_manager_v1", 1),
    ("wp_viewporter", 1),
    ("wp_fractional_scale_manager_v1", 1),
    ("wp_cursor_shape_manager_v1", 1),
    ("zxdg_decoration_manager_v1", 1),
    ("zwp_relative_pointer_manager_v1", 1),
    ("zwp_pointer_constraints_v1", 1),
    ("wp_single_pixel_buffer_manager_v1", 1),
    ("wp_presentation", 1),
    ("zwp_linux_dmabuf_v1", 4),
];
const AR24: u32 = 0x3432_5241;
const XR24: u32 = 0x3432_5258;

pub(super) struct World {
    pub srv: Server,
    pub comp: Compositor,
}
impl World {
    pub fn new() -> World {
        let mut srv = Server::new().unwrap();
        let mut comp =
            Compositor::new(&mut srv.core, OutputInfo::default(), &crate::xkb::US).unwrap();
        comp.enable_dmabuf(
            &mut srv.core,
            crate::DmabufConfig {
                main_device: 0xe280,
                formats: vec![(AR24, 0), (XR24, 0)],
                render_node: None,
            },
        )
        .unwrap();
        World { srv, comp }
    }
    pub fn connect(&mut self) -> (ClientId, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        let c = self.srv.add_client(&mut self.comp, a).unwrap();
        b.set_nonblocking(true).unwrap();
        (c, b)
    }
}

/// What the simulated host knows: surfaces it heard of, dmabuf commits it owes `buffer_done`.
#[derive(Default)]
pub(super) struct HostSim {
    surfaces: Vec<(ClientId, u32)>,
    owed: Vec<(ClientId, u32, u64)>,
    pub frame_bytes: usize,
    /// Why the server cut clients off (reason with digits stripped -> count).
    pub kills: BTreeMap<String, usize>,
    /// Compositor events seen, by kind (how deep the inputs reach).
    pub seen: BTreeMap<String, usize>,
}
impl HostSim {
    /// One host turn: take the compositor's events (as `host.rs::run` does), then a few host
    /// commands chosen by `rng`, each behind the same guard `host.rs::apply` puts on it.
    pub fn turn(&mut self, w: &mut World, rng: &mut Rng) {
        for (_, _, why) in w.srv.core.killed.drain(..) {
            let why: String = why.chars().filter(|c| !c.is_ascii_digit()).collect();
            *self.kills.entry(why).or_default() += 1;
        }
        for e in w.comp.take_events() {
            let kind = format!("{e:?}");
            let kind = kind.split([' ', '(', '{']).next().unwrap_or("").to_string();
            let kind = match &e {
                UiEvent::Commit {
                    buffer: BufferUpdate::Attach(_),
                    ..
                } => "Commit(shm)".into(),
                UiEvent::Commit {
                    buffer: BufferUpdate::Dmabuf(_),
                    ..
                } => "Commit(dmabuf)".into(),
                _ => kind,
            };
            *self.seen.entry(kind).or_default() += 1;
            match e {
                UiEvent::Commit {
                    surface, buffer, ..
                } => {
                    self.note(surface);
                    match buffer {
                        BufferUpdate::Attach(f) => self.frame_bytes += f.data.len(),
                        BufferUpdate::Dmabuf(d) => {
                            self.owed.push((surface.0, d.buffer, d.commit_id))
                        }
                        _ => {}
                    }
                }
                UiEvent::ToplevelNew { surface } | UiEvent::Mapped { surface } => {
                    self.note(surface)
                }
                UiEvent::PopupNew { surface, .. } => self.note(surface),
                UiEvent::ClientGone(c) => {
                    self.surfaces.retain(|k| k.0 != c);
                    self.owed.retain(|o| o.0 != c);
                }
                _ => {}
            }
        }
        let core = &mut w.srv.core;
        let comp = &mut w.comp;
        for _ in 0..rng.below(4) {
            let k = if self.surfaces.is_empty() || rng.chance(1, 8) {
                (rng.below(4) as u32, rng.below(40) as u32)
            } else {
                self.surfaces[rng.below(self.surfaces.len())]
            };
            let (x, y) = (rng.int() as f64 / 7.0, rng.int() as f64 / 3.0);
            let t = rng.next() as u32;
            let focused = comp.input.pointer_focus == Some(k);
            match rng.below(17) {
                0 => {
                    let states: Vec<u32> =
                        (0..rng.below(4)).map(|_| 1 + rng.below(4) as u32).collect();
                    comp.configure_toplevel(core, k, rng.int().max(0), rng.int().max(0), &states)
                }
                1 => comp.close_toplevel(core, k),
                2 => {
                    if comp.has_live_xdg(core, k) {
                        comp.keyboard_focus(core, Some(k))
                    }
                }
                3 => comp.keyboard_focus(core, None),
                4 => comp.release_all_keys(core, t),
                5 => comp.key(core, t, rng.below(0x300) as u16, rng.chance(1, 2)),
                6 => {
                    if comp.surface_is_live(core, k) {
                        comp.pointer_enter(core, k, x, y)
                    }
                }
                7 => {
                    if focused {
                        comp.pointer_leave(core)
                    }
                }
                8 => {
                    if comp.surface_is_live(core, k) {
                        if focused {
                            comp.pointer_motion(core, t, x, y)
                        } else {
                            comp.pointer_enter(core, k, x, y)
                        }
                    }
                }
                9 => {
                    if focused && comp.surface_is_live(core, k) {
                        let _ = comp.pointer_button(
                            core,
                            t,
                            0x110 + rng.below(8) as u32,
                            rng.chance(1, 2),
                        );
                    }
                }
                10 => {
                    if focused && comp.surface_is_live(core, k) {
                        comp.pointer_scroll(core, t, x, y)
                    }
                }
                11 => {
                    if focused && comp.surface_is_live(core, k) {
                        comp.pointer_wheel(core, t, x / 1e6, y / 1e6)
                    }
                }
                12 => comp.frame_done(core, k, t),
                13 => {
                    let (ow, oh) = (rng.below(5000) as i32, rng.below(5000) as i32);
                    comp.set_output_size(core, ow, oh);
                    if ow > 0 && oh > 0 {
                        comp.popup_bounds = crate::linux::compositor::Rect::new(0, 0, ow, oh);
                    }
                }
                14 => comp.set_scale(core, [1.0, 1.25, 2.0, 3.0][rng.below(4)]),
                15 => comp.dismiss_popup(core, k),
                _ => {
                    let text = if rng.chance(1, 3) {
                        String::new()
                    } else {
                        "fuzz clipboard".into()
                    };
                    comp.set_host_selection(core, crate::linux::compositor::Board::Clipboard, text)
                }
            }
        }
        // Answer owed dmabuf commits, some now, some later (the real host coalesces).
        let mut i = 0;
        while i < self.owed.len() {
            if rng.chance(2, 3) {
                let (c, b, cid) = self.owed.swap_remove(i);
                comp.buffer_done(core, c, b, cid, None);
            } else {
                i += 1;
            }
        }
    }
    fn note(&mut self, k: (ClientId, u32)) {
        if !self.surfaces.contains(&k) {
            self.surfaces.push(k);
            if self.surfaces.len() > 64 {
                self.surfaces.remove(0);
            }
        }
    }
}

/// Reads and discards whatever the server sent the client (closing any fds that came along).
pub(super) fn drain_client(s: &UnixStream) {
    drain_client_into(s, &mut Vec::new());
}
/// As [`drain_client`], keeping the bytes (for a client that reads configure serials).
pub(super) fn drain_client_into(s: &UnixStream, keep: &mut Vec<u8>) {
    // The descriptors that came with them are closed as this returns.
    drain_client_with_fds(s, keep, &mut Vec::new());
}
/// As [`drain_client_into`], keeping the descriptors too, open (for a client that holds on to
/// a pipe it was sent).
pub(super) fn drain_client_with_fds(s: &UnixStream, keep: &mut Vec<u8>, fds: &mut Vec<OwnedFd>) {
    let mut tmp = [0u8; 16384];
    loop {
        let mut ctl = [0u64; 64];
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
        let n = unsafe { recvmsg(s.as_raw_fd(), &mut msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC) };
        if msg.controllen >= std::mem::size_of::<cmsghdr>() {
            // SAFETY: the kernel wrote at least one header into `ctl`.
            let h = unsafe { std::ptr::read_unaligned(ctl.as_ptr().cast::<cmsghdr>()) };
            if h.level == SOL_SOCKET && h.kind == SCM_RIGHTS && h.len <= std::mem::size_of_val(&ctl)
            {
                for i in 0..(h.len - cmsg_len(0)) / 4 {
                    // SAFETY: SCM_RIGHTS data lies inside `ctl` (bounded by h.len above).
                    let fd = unsafe {
                        std::ptr::read_unaligned(
                            ctl.as_ptr()
                                .cast::<u8>()
                                .add(cmsg_len(0) + i * 4)
                                .cast::<i32>(),
                        )
                    };
                    // SAFETY: the kernel just installed `fd` for us, and nothing else owns it.
                    fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
                }
            }
        }
        if n <= 0 {
            return;
        }
        if keep.len() < 1 << 20 {
            keep.extend_from_slice(&tmp[..n as usize]);
        }
    }
}

/// Scans whole events in `inbuf` (consuming them) for `xdg_surface.configure` on `xdg` ids.
fn note_serials(inbuf: &mut Vec<u8>, xdg: &HashSet<u32>, serials: &mut HashMap<u32, u32>) {
    let mut at = 0;
    while let Some((id, op, size)) = peek_header(&inbuf[at..]) {
        if size < HEADER || at + size > inbuf.len() {
            break;
        }
        if op == xdg_surface::EVT_CONFIGURE && size == 12 && xdg.contains(&id) {
            let v = u32::from_ne_bytes(inbuf[at + 8..at + 12].try_into().unwrap());
            serials.insert(id, v);
        }
        at += size;
    }
    inbuf.drain(..at);
}

/// What the compositor and core still hold for client `c` (expected: nothing once it is gone).
pub(super) fn leftovers(w: &World, c: ClientId) -> Vec<String> {
    let mut out = Vec::new();
    if w.srv.core.has_client(c) {
        out.push("core still has the client".into());
    }
    let objs = w.comp.objs.keys().filter(|k| k.0 == c).count();
    if objs > 0 {
        out.push(format!("{objs} compositor objects"));
    }
    if w.comp.pending_commits.values().any(|p| p.client == c) {
        out.push("pending dmabuf commits".into());
    }
    if w.comp.blocked_clients.contains(&c) {
        out.push("blocked_clients entry".into());
    }
    if w.comp.fractional.iter().any(|x| x.0 == c) {
        out.push("fractional-scale entry".into());
    }
    if w.comp.outputs.iter().any(|x| x.0 == c) {
        out.push("wl_output entry".into());
    }
    if w.comp.surfaces.iter().any(|x| x.0 == c) {
        out.push("surface index entry".into());
    }
    if w.comp.shm_pending.keys().any(|k| k.0 == c) {
        out.push("wl_shm buffer still to be read".into());
    }
    if w.comp.shm_release_owed.iter().any(|x| x.0 == c) {
        out.push("wl_buffer release still owed".into());
    }
    if w.comp.shm_errors_owed.iter().any(|x| x.0 == c) {
        out.push("wl_shm error still owed".into());
    }
    if w.comp.parent_popup_bounds.keys().any(|k| k.0 == c) {
        out.push("parent_popup_bounds entry".into());
    }
    if w.comp.input.pointer_focus.is_some_and(|k| k.0 == c) {
        out.push("pointer focus".into());
    }
    if w.comp.input.kb_focus.is_some_and(|k| k.0 == c) {
        out.push("keyboard focus".into());
    }
    for (i, b) in w.comp.boards.iter().enumerate() {
        if b.devices.contains_key(&c) {
            out.push(format!("board {i} devices"));
        }
        if matches!(b.source, Some(crate::linux::compositor::data::Source::Client(sc, _)) if sc == c)
        {
            out.push(format!("board {i} source"));
        }
        if b.want_read.is_some_and(|(wc, _)| wc == c) {
            out.push(format!("board {i} selection still to be read"));
        }
    }
    out
}

// ---- input generation ----

struct Obj {
    id: u32,
    iface: &'static Interface,
    version: u32,
}
pub(super) struct Gen {
    objs: Vec<Obj>,
    next: u32,
    /// Version new objects get (their parent's).
    ver: u32,
    /// 1 = every value hostile-random; larger = mostly plausible values, so inputs get deep.
    calm: usize,
}
/// One encoded request and the fds that travel with it.
pub(super) type Msg = (Vec<u8>, Vec<OwnedFd>);

impl Gen {
    pub fn new() -> Self {
        Self {
            objs: vec![Obj {
                id: 1,
                iface: &wl_display::INTERFACE,
                version: 1,
            }],
            next: 2,
            ver: 1,
            calm: 1,
        }
    }
    fn fresh(&mut self, rng: &mut Rng, iface: &'static Interface) -> u32 {
        let id = if rng.chance(1, 40 * self.calm) && self.objs.len() > 1 {
            // reuse a live id: the server must refuse it
            self.objs[rng.below(self.objs.len())].id
        } else if rng.chance(1, 200 * self.calm) {
            [0, 0xff00_0000, u32::MAX, 0x7fff_ffff][rng.below(4)]
        } else {
            let id = self.next;
            self.next += 1;
            id
        };
        if id != 0 {
            self.objs.push(Obj {
                id,
                iface,
                version: self.ver,
            });
        }
        id
    }
    fn of(&mut self, rng: &mut Rng, want: &str, opt: bool) -> u32 {
        if opt && rng.chance(1, 4) {
            return 0;
        }
        if rng.chance(1, 30 * self.calm) {
            return [
                0,
                rng.below(64) as u32,
                0xff00_0000 + rng.below(8) as u32,
                u32::MAX,
            ][rng.below(4)];
        }
        let cands: Vec<u32> = self
            .objs
            .iter()
            .filter(|o| want.is_empty() || o.iface.name == want)
            .map(|o| o.id)
            .collect();
        if cands.is_empty() && opt && self.calm > 1 {
            return 0;
        }
        if cands.is_empty() || rng.chance(1, 40 * self.calm) {
            // a live object of the wrong type
            return self.objs[rng.below(self.objs.len())].id;
        }
        cands[rng.below(cands.len())]
    }
    fn string(rng: &mut Rng) -> String {
        const WORDS: [&str; 8] = [
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
            "STRING",
            "app.fuzz",
            "",
            "é—✓",
            "image/png",
        ];
        match rng.below(6) {
            0..=2 => WORDS[rng.below(WORDS.len())].into(),
            3 => (0..rng.below(64))
                .map(|_| (b'a' + rng.below(26) as u8) as char)
                .collect(),
            4 => "x".repeat(rng.below(4000)),
            _ => {
                let n = rng.below(40);
                String::from_utf8_lossy(&rng.bytes(n)).replace('\0', "0")
            }
        }
    }
    fn fd(rng: &mut Rng) -> OwnedFd {
        match rng.below(10) {
            0 => pipe_pair().0,
            1 => pipe_pair().1,
            2 => memfd(0, None),
            _ => {
                let len = [1u64, 4096, 16384, 65536, 1 << 20, 64 << 20][rng.below(6)];
                let head = rng.bytes(64);
                memfd(len, Some(&head))
            }
        }
    }
    /// Values for one request: mostly schema-random, sometimes a shape that gets past validation.
    fn args(&mut self, rng: &mut Rng, iface: &'static Interface, op: u16) -> Vec<Value> {
        let msg = &iface.requests[op as usize];
        let smart = !rng.chance(1, 2 + self.calm / 4);
        let (w, h) = (1 + rng.below(64) as i32, 1 + rng.below(64) as i32);
        if smart {
            match (iface.name, op) {
                ("wl_shm", wl_shm::REQ_CREATE_POOL) => {
                    let len = [4096u64, 65536, 1 << 20][rng.below(3)];
                    let id = self.fresh(rng, &wl_shm_pool::INTERFACE);
                    return vec![
                        Value::NewId(id),
                        Value::Fd(memfd(len, None)),
                        Value::Int(len as i32),
                    ];
                }
                ("wl_shm_pool", wl_shm_pool::REQ_CREATE_BUFFER) => {
                    let id = self.fresh(rng, &wl_buffer::INTERFACE);
                    return vec![
                        Value::NewId(id),
                        Value::Int(0),
                        Value::Int(w),
                        Value::Int(h),
                        Value::Int(w * 4),
                        Value::Uint(rng.below(2) as u32),
                    ];
                }
                ("zwp_linux_buffer_params_v1", zwp_linux_buffer_params_v1::REQ_ADD) => {
                    return vec![
                        Value::Fd(memfd(65536, None)),
                        Value::Uint(0),
                        Value::Uint(0),
                        Value::Uint(w as u32 * 4),
                        Value::Uint(0),
                        Value::Uint(0),
                    ];
                }
                ("zwp_linux_buffer_params_v1", zwp_linux_buffer_params_v1::REQ_CREATE_IMMED) => {
                    let id = self.fresh(rng, &wl_buffer::INTERFACE);
                    return vec![
                        Value::NewId(id),
                        Value::Int(w),
                        Value::Int(h),
                        Value::Uint([AR24, XR24][rng.below(2)]),
                        Value::Uint(0),
                    ];
                }
                ("wl_surface", wl_surface::REQ_ATTACH) => {
                    let b = self.of(rng, "wl_buffer", true);
                    return vec![Value::Object(b), Value::Int(0), Value::Int(0)];
                }
                _ => {}
            }
        }
        let mut out = Vec::with_capacity(msg.args.len());
        for t in msg.args {
            out.push(match t {
                ArgType::Int if !rng.chance(1, self.calm) => Value::Int(rng.below(600) as i32 - 50),
                ArgType::Uint if !rng.chance(1, self.calm) => Value::Uint(rng.below(10) as u32),
                ArgType::Fixed if !rng.chance(1, self.calm) => {
                    Value::Fixed(rng.below(200_000) as i32)
                }
                ArgType::Int => Value::Int(rng.int()),
                ArgType::Uint => Value::Uint(rng.uint()),
                ArgType::Fixed => Value::Fixed(rng.int()),
                ArgType::Str => Value::Str(Some(Self::string(rng))),
                ArgType::StrOpt => Value::Str((!rng.chance(1, 4)).then(|| Self::string(rng))),
                ArgType::Array => {
                    let n = [0, 4, 8, rng.below(64), rng.below(4000)][rng.below(5)];
                    Value::Array(rng.bytes(n))
                }
                ArgType::Fd => Value::Fd(Self::fd(rng)),
                ArgType::Object(want) => Value::Object(self.of(rng, want, false)),
                ArgType::ObjectOpt(want) => Value::Object(self.of(rng, want, true)),
                ArgType::NewId(want) => {
                    let i = find(want).unwrap();
                    Value::NewId(self.fresh(rng, i))
                }
                ArgType::NewIdDyn => {
                    let gi = rng.below(GLOBALS.len());
                    let (mut name, ver) = GLOBALS[gi];
                    if rng.chance(1, 30 * self.calm) {
                        name = GLOBALS[rng.below(GLOBALS.len())].0;
                    }
                    let version = if rng.chance(1, 20 * self.calm) {
                        rng.uint()
                    } else {
                        1 + rng.below(ver as usize) as u32
                    };
                    let iface = find(name).unwrap();
                    self.ver = version;
                    let id = self.fresh(rng, iface);
                    // registry.bind's first argument is the global name; fix it up below
                    out.push(Value::NewIdDyn {
                        interface: name.into(),
                        version,
                        id,
                    });
                    let gname = if rng.chance(1, 30 * self.calm) {
                        rng.uint()
                    } else {
                        gi as u32 + 1
                    };
                    out[0] = Value::Uint(gname);
                    continue;
                }
            });
        }
        out
    }
    /// One schema-shaped request on a live object.
    pub fn request(&mut self, rng: &mut Rng) -> Option<Msg> {
        // Bias toward recent objects, so chains (surface -> xdg_surface -> toplevel) form.
        let n = self.objs.len();
        if n == 0 {
            return None;
        }
        let i = if rng.chance(2, 3) {
            n - 1 - rng.below(n.min(12))
        } else {
            rng.below(n)
        };
        let (id, iface, version) = (self.objs[i].id, self.objs[i].iface, self.objs[i].version);
        if iface.requests.is_empty() {
            return None;
        }
        self.ver = version;
        // Commits are what move state; give surfaces extra.
        let op = if iface.name == "wl_surface" && rng.chance(1, 3) {
            wl_surface::REQ_COMMIT
        } else {
            let ok: Vec<u16> = (0..iface.requests.len() as u16)
                .filter(|&o| iface.requests[o as usize].since <= version)
                .collect();
            if rng.chance(1, 20 * self.calm) {
                rng.below(iface.requests.len()) as u16
            } else if ok.is_empty() {
                return None;
            } else {
                ok[rng.below(ok.len())]
            }
        };
        if !rng.chance(1, self.calm) {
            let missing = iface.requests[op as usize].args.iter().any(|t| match t {
                ArgType::Object(want) if !want.is_empty() => {
                    !self.objs.iter().any(|o| o.iface.name == *want)
                }
                _ => false,
            });
            if missing {
                return None;
            }
        }
        let args = self.args(rng, iface, op);
        let mut fds = Vec::new();
        let bytes = encode(id, op, iface.requests[op as usize].args, args, &mut fds).ok()?;
        if iface.requests[op as usize].destructor && !rng.chance(1, 5 * self.calm) {
            self.objs.retain(|o| o.id != id);
        }
        Some((bytes, fds))
    }
    fn find_obj(&self, rng: &mut Rng, name: &str) -> Option<u32> {
        let c: Vec<u32> = self
            .objs
            .iter()
            .filter(|o| o.iface.name == name)
            .map(|o| o.id)
            .collect();
        (!c.is_empty()).then(|| c[rng.below(c.len())])
    }
    fn version_of(&self, id: u32) -> u32 {
        self.objs
            .iter()
            .rev()
            .find(|o| o.id == id)
            .map_or(1, |o| o.version)
    }
    /// Encodes one request on `id` (interface looked up from the generator's map).
    fn put(&mut self, out: &mut Vec<Msg>, id: u32, op: u16, args: Vec<Value>) {
        let Some(iface) = self.objs.iter().rev().find(|o| o.id == id).map(|o| o.iface) else {
            return;
        };
        let Some(m) = iface.requests.get(op as usize) else {
            return;
        };
        let mut fds = Vec::new();
        if let Ok(b) = encode(id, op, m.args, args, &mut fds) {
            out.push((b, fds));
        }
    }
    fn child(&mut self, parent: u32, iface: &'static Interface) -> u32 {
        self.ver = self.version_of(parent);
        let id = self.next;
        self.next += 1;
        self.objs.push(Obj {
            id,
            iface,
            version: self.ver,
        });
        id
    }
    fn buffer(&mut self, rng: &mut Rng, out: &mut Vec<Msg>, w: i32, h: i32) -> Option<u32> {
        if rng.chance(1, 3) {
            let dm = self.find_obj(rng, "zwp_linux_dmabuf_v1")?;
            let params = self.child(dm, &zwp_linux_buffer_params_v1::INTERFACE);
            self.put(
                out,
                dm,
                zwp_linux_dmabuf_v1::REQ_CREATE_PARAMS,
                vec![Value::NewId(params)],
            );
            let stride = (w * 4) as u32;
            let fd = memfd((stride * h as u32) as u64, None);
            self.put(
                out,
                params,
                zwp_linux_buffer_params_v1::REQ_ADD,
                vec![
                    Value::Fd(fd),
                    Value::Uint(0),
                    Value::Uint(0),
                    Value::Uint(stride),
                    Value::Uint(0),
                    Value::Uint(0),
                ],
            );
            let b = self.child(params, &wl_buffer::INTERFACE);
            self.put(
                out,
                params,
                zwp_linux_buffer_params_v1::REQ_CREATE_IMMED,
                vec![
                    Value::NewId(b),
                    Value::Int(w),
                    Value::Int(h),
                    Value::Uint(AR24),
                    Value::Uint(0),
                ],
            );
            return Some(b);
        }
        let shm = self.find_obj(rng, "wl_shm")?;
        let len = (w * h * 4) as u64;
        let pool = self.child(shm, &wl_shm_pool::INTERFACE);
        self.put(
            out,
            shm,
            wl_shm::REQ_CREATE_POOL,
            vec![
                Value::NewId(pool),
                Value::Fd(memfd(len, None)),
                Value::Int(len as i32),
            ],
        );
        let b = self.child(pool, &wl_buffer::INTERFACE);
        self.put(
            out,
            pool,
            wl_shm_pool::REQ_CREATE_BUFFER,
            vec![
                Value::NewId(b),
                Value::Int(0),
                Value::Int(w),
                Value::Int(h),
                Value::Int(w * 4),
                Value::Uint(rng.below(2) as u32),
            ],
        );
        Some(b)
    }
    fn attach_commit(&mut self, rng: &mut Rng, out: &mut Vec<Msg>, s: u32) {
        let (w, h) = (1 + rng.below(48) as i32, 1 + rng.below(48) as i32);
        if let Some(b) = self.buffer(rng, out, w, h) {
            self.put(
                out,
                s,
                wl_surface::REQ_ATTACH,
                vec![Value::Object(b), Value::Int(0), Value::Int(0)],
            );
        }
        if rng.chance(1, 2) {
            let cb = self.child(s, &wl_callback::INTERFACE);
            self.put(out, s, wl_surface::REQ_FRAME, vec![Value::NewId(cb)]);
        }
        self.put(out, s, wl_surface::REQ_COMMIT, vec![]);
    }
    /// A plausible multi-request scenario (window, popup, subsurface, selection), so random
    /// requests that follow land on objects in interesting states.
    pub fn recipe(&mut self, rng: &mut Rng) -> Vec<Msg> {
        let mut out = Vec::new();
        let Some(comp) = self.find_obj(rng, "wl_compositor") else {
            return out;
        };
        match rng.below(5) {
            0 | 1 => {
                // toplevel (or popup on an existing xdg_surface)
                let Some(wm) = self.find_obj(rng, "xdg_wm_base") else {
                    return out;
                };
                let parent = self.find_obj(rng, "xdg_surface");
                let s = self.child(comp, &wl_surface::INTERFACE);
                self.put(
                    &mut out,
                    comp,
                    wl_compositor::REQ_CREATE_SURFACE,
                    vec![Value::NewId(s)],
                );
                let x = self.child(wm, &xdg_surface::INTERFACE);
                self.put(
                    &mut out,
                    wm,
                    xdg_wm_base::REQ_GET_XDG_SURFACE,
                    vec![Value::NewId(x), Value::Object(s)],
                );
                if let (Some(p), true) = (parent, rng.chance(1, 2)) {
                    let pos = self.child(wm, &xdg_positioner::INTERFACE);
                    self.put(
                        &mut out,
                        wm,
                        xdg_wm_base::REQ_CREATE_POSITIONER,
                        vec![Value::NewId(pos)],
                    );
                    let (w, h) = (1 + rng.below(300) as i32, 1 + rng.below(300) as i32);
                    self.put(
                        &mut out,
                        pos,
                        xdg_positioner::REQ_SET_SIZE,
                        vec![Value::Int(w), Value::Int(h)],
                    );
                    self.put(
                        &mut out,
                        pos,
                        xdg_positioner::REQ_SET_ANCHOR_RECT,
                        vec![
                            Value::Int(rng.int()),
                            Value::Int(rng.int()),
                            Value::Int(rng.below(100) as i32 + 1),
                            Value::Int(rng.below(100) as i32 + 1),
                        ],
                    );
                    self.put(
                        &mut out,
                        pos,
                        xdg_positioner::REQ_SET_ANCHOR,
                        vec![Value::Uint(rng.below(9) as u32)],
                    );
                    self.put(
                        &mut out,
                        pos,
                        xdg_positioner::REQ_SET_GRAVITY,
                        vec![Value::Uint(rng.below(9) as u32)],
                    );
                    self.put(
                        &mut out,
                        pos,
                        xdg_positioner::REQ_SET_CONSTRAINT_ADJUSTMENT,
                        vec![Value::Uint(rng.below(64) as u32)],
                    );
                    self.put(
                        &mut out,
                        pos,
                        xdg_positioner::REQ_SET_OFFSET,
                        vec![Value::Int(rng.int()), Value::Int(rng.int())],
                    );
                    let pp = self.child(x, &xdg_popup::INTERFACE);
                    self.put(
                        &mut out,
                        x,
                        xdg_surface::REQ_GET_POPUP,
                        vec![Value::NewId(pp), Value::Object(p), Value::Object(pos)],
                    );
                } else {
                    let t = self.child(x, &xdg_toplevel::INTERFACE);
                    self.put(
                        &mut out,
                        x,
                        xdg_surface::REQ_GET_TOPLEVEL,
                        vec![Value::NewId(t)],
                    );
                    self.put(
                        &mut out,
                        t,
                        xdg_toplevel::REQ_SET_TITLE,
                        vec![Value::Str(Some(Self::string(rng)))],
                    );
                }
                if rng.chance(1, 2) {
                    self.put(
                        &mut out,
                        x,
                        xdg_surface::REQ_SET_WINDOW_GEOMETRY,
                        vec![
                            Value::Int(rng.below(10) as i32),
                            Value::Int(rng.below(10) as i32),
                            Value::Int(1 + rng.below(200) as i32),
                            Value::Int(1 + rng.below(200) as i32),
                        ],
                    );
                }
                self.put(&mut out, s, wl_surface::REQ_COMMIT, vec![]);
                self.put(
                    &mut out,
                    x,
                    xdg_surface::REQ_ACK_CONFIGURE,
                    vec![Value::Uint(0)],
                );
                self.attach_commit(rng, &mut out, s);
            }
            2 => {
                // subsurface under an existing surface
                let Some(sc) = self.find_obj(rng, "wl_subcompositor") else {
                    return out;
                };
                let Some(parent) = self.find_obj(rng, "wl_surface") else {
                    return out;
                };
                let s = self.child(comp, &wl_surface::INTERFACE);
                self.put(
                    &mut out,
                    comp,
                    wl_compositor::REQ_CREATE_SURFACE,
                    vec![Value::NewId(s)],
                );
                let sub = self.child(sc, &wl_subsurface::INTERFACE);
                self.put(
                    &mut out,
                    sc,
                    wl_subcompositor::REQ_GET_SUBSURFACE,
                    vec![Value::NewId(sub), Value::Object(s), Value::Object(parent)],
                );
                self.put(
                    &mut out,
                    sub,
                    wl_subsurface::REQ_SET_POSITION,
                    vec![Value::Int(rng.int()), Value::Int(rng.int())],
                );
                if rng.chance(1, 3) {
                    self.put(&mut out, sub, wl_subsurface::REQ_SET_DESYNC, vec![]);
                }
                self.attach_commit(rng, &mut out, s);
                self.put(&mut out, parent, wl_surface::REQ_COMMIT, vec![]);
            }
            3 => {
                // a buffer on an existing surface
                if let Some(s) = self.find_obj(rng, "wl_surface") {
                    self.attach_commit(rng, &mut out, s);
                }
            }
            _ => {
                // selection
                let Some(seat) = self.find_obj(rng, "wl_seat") else {
                    return out;
                };
                let Some(dm) = self.find_obj(rng, "wl_data_device_manager") else {
                    return out;
                };
                let dev = self.child(dm, &wl_data_device::INTERFACE);
                self.put(
                    &mut out,
                    dm,
                    wl_data_device_manager::REQ_GET_DATA_DEVICE,
                    vec![Value::NewId(dev), Value::Object(seat)],
                );
                let src = self.child(dm, &wl_data_source::INTERFACE);
                self.put(
                    &mut out,
                    dm,
                    wl_data_device_manager::REQ_CREATE_DATA_SOURCE,
                    vec![Value::NewId(src)],
                );
                self.put(
                    &mut out,
                    src,
                    wl_data_source::REQ_OFFER,
                    vec![Value::Str(Some("text/plain;charset=utf-8".into()))],
                );
                self.put(
                    &mut out,
                    dev,
                    wl_data_device::REQ_SET_SELECTION,
                    vec![Value::Object(src), Value::Uint(rng.below(64) as u32)],
                );
                let p = self.child(seat, &wl_pointer::INTERFACE);
                self.put(
                    &mut out,
                    seat,
                    wl_seat::REQ_GET_POINTER,
                    vec![Value::NewId(p)],
                );
                let k = self.child(seat, &wl_keyboard::INTERFACE);
                self.put(
                    &mut out,
                    seat,
                    wl_seat::REQ_GET_KEYBOARD,
                    vec![Value::NewId(k)],
                );
            }
        }
        out
    }
    /// get_registry + binds of most globals.
    pub fn prologue(&mut self, rng: &mut Rng) -> Vec<Msg> {
        let mut out = Vec::new();
        let reg = self.fresh(rng, &wl_registry::INTERFACE);
        let mut fds = Vec::new();
        out.push((
            encode(
                1,
                wl_display::REQ_GET_REGISTRY,
                wl_display::INTERFACE.requests[1].args,
                vec![Value::NewId(reg)],
                &mut fds,
            )
            .unwrap(),
            fds,
        ));
        for (gi, (name, ver)) in GLOBALS.iter().enumerate() {
            if rng.chance(1, 6) {
                continue;
            }
            let iface = find(name).unwrap();
            let version = 1 + rng.below(*ver as usize) as u32;
            self.ver = version;
            let id = self.fresh(rng, iface);
            let mut fds = Vec::new();
            out.push((
                encode(
                    reg,
                    wl_registry::REQ_BIND,
                    wl_registry::INTERFACE.requests[0].args,
                    vec![
                        Value::Uint(gi as u32 + 1),
                        Value::NewIdDyn {
                            interface: (*name).into(),
                            version,
                            id,
                        },
                    ],
                    &mut fds,
                )
                .unwrap(),
                fds,
            ));
        }
        out
    }
}

/// Byte-level damage to an encoded stream.
pub(super) fn mutate(rng: &mut Rng, b: &mut Vec<u8>) {
    if b.is_empty() {
        b.extend(rng.bytes(8));
    }
    for _ in 0..1 + rng.below(4) {
        let len = b.len().max(1);
        match rng.below(8) {
            0 => {
                let i = rng.below(len);
                if i < b.len() {
                    b[i] ^= 1 << rng.below(8);
                }
            }
            1 => b.truncate(rng.below(len)),
            2 => {
                // splice a random slice somewhere else
                let (s, e) = (rng.below(len), rng.below(len));
                let (s, e) = (s.min(e), s.max(e).min(b.len()));
                let piece = b[s.min(b.len())..e].to_vec();
                let at = rng.below(b.len() + 1);
                b.splice(at..at, piece);
            }
            3 => {
                // repeat a word-aligned chunk
                let s = rng.below(len) & !3;
                let e = (s + 4 * (1 + rng.below(16))).min(b.len());
                if s < e {
                    let piece = b[s..e].to_vec();
                    for _ in 0..1 + rng.below(8) {
                        b.extend_from_slice(&piece);
                    }
                }
            }
            4 => {
                // overwrite a word with an extreme value
                let i = rng.below(len) & !3;
                if i + 4 <= b.len() {
                    let v = [
                        0u32,
                        1,
                        3,
                        4,
                        8,
                        0xffff,
                        0x1000_0000,
                        u32::MAX,
                        0x7fff_ffff,
                        4093,
                    ][rng.below(10)];
                    b[i..i + 4].copy_from_slice(&v.to_ne_bytes());
                }
            }
            5 => {
                // rewrite a header's size/opcode word
                let i = (rng.below(len) & !7) + 4;
                if i + 4 <= b.len() {
                    let size = [0u32, 4, 8, 12, 4096, 4100, 0xfffc, 0xffff][rng.below(8)];
                    let op = rng.below(8) as u32;
                    b[i..i + 4].copy_from_slice(&((size << 16) | op).to_ne_bytes());
                }
            }
            6 => {
                let at = rng.below(b.len() + 1);
                let n = rng.below(32);
                let junk = rng.bytes(n);
                b.splice(at..at, junk);
            }
            _ => {
                let i = rng.below(len);
                if i < b.len() {
                    b[i] = rng.next() as u8;
                }
            }
        }
    }
}

// ---- driving one input ----

/// Outcome of one input.
#[derive(Default)]
pub(super) struct Outcome {
    /// A panic left the server's call stack (it would end the server thread).
    pub escaped: Option<String>,
    /// Panics `Core::dispatch` caught (the client was cut off with "internal server error").
    pub caught: Vec<String>,
    pub leftovers: Vec<String>,
    pub elapsed: Duration,
    pub peak_bytes: usize,
}

/// Sends `msgs` (bytes optionally mutated as one stream) to a fresh client, lets the host take
/// turns, disconnects, and reports.
pub(super) fn run_input(
    w: &mut World,
    host: &mut HostSim,
    rng: &mut Rng,
    (msgs, mode, xdg): (Vec<Msg>, u8, HashSet<u32>),
) -> Outcome {
    let mut inbuf = Vec::new();
    let mut serials: HashMap<u32, u32> = HashMap::new();
    let t0 = Instant::now();
    let base = alloc_mark();
    let mut out = Outcome::default();
    let (c, s) = w.connect();
    // In byte modes, the fds of all messages ride with the first chunk.
    let chunks: Vec<Msg> = match mode {
        0 => msgs,
        _ => {
            let mut bytes = Vec::new();
            let mut fds = Vec::new();
            for (b, f) in msgs {
                bytes.extend(b);
                fds.extend(f);
            }
            if mode == 1 {
                mutate(rng, &mut bytes);
            } else {
                // a valid prologue was already in `bytes`; append random noise
                let n = rng.below(600);
                bytes.extend(rng.bytes(n));
            }
            fds.truncate(28);
            vec![(bytes, fds)]
        }
    };
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for (mut bytes, fds) in chunks {
            // A well-behaved client acks the configure it got: patch in the latest serial.
            if let Some((id, op, 12)) = peek_header(&bytes) {
                if op == xdg_surface::REQ_ACK_CONFIGURE && xdg.contains(&id) && !rng.chance(1, 64) {
                    w.srv.run_once(&mut w.comp, 0).unwrap();
                    host.turn(w, rng);
                    w.srv.settle(&mut w.comp);
                    drain_client_into(&s, &mut inbuf);
                    note_serials(&mut inbuf, &xdg, &mut serials);
                    if let Some(v) = serials.get(&id) {
                        bytes[8..12].copy_from_slice(&v.to_ne_bytes());
                    }
                }
            }
            let mut off = 0;
            let mut first = true;
            let mut stalls = 0;
            while off < bytes.len() {
                let n = send_with_fds(&s, &bytes[off..], if first { &fds } else { &[] });
                if n == 0 {
                    stalls += 1;
                    if stalls > 200 || !w.srv.core.has_client(c) {
                        break;
                    }
                } else {
                    first = false;
                    off += n;
                }
                if n == 0 || rng.chance(1, 16) {
                    w.srv.run_once(&mut w.comp, 0).unwrap();
                    host.turn(w, rng);
                    w.srv.settle(&mut w.comp);
                    drain_client_into(&s, &mut inbuf);
                    note_serials(&mut inbuf, &xdg, &mut serials);
                }
            }
            if rng.chance(1, 4) {
                w.srv.run_once(&mut w.comp, 0).unwrap();
                host.turn(w, rng);
                w.srv.settle(&mut w.comp);
                drain_client(&s);
            }
        }
        for _ in 0..3 {
            w.srv.run_once(&mut w.comp, 0).unwrap();
            host.turn(w, rng);
            w.srv.settle(&mut w.comp);
            drain_client(&s);
        }
        drop(s);
        for _ in 0..20 {
            if !w.srv.core.has_client(c) {
                break;
            }
            w.srv.run_once(&mut w.comp, 0).unwrap();
            host.turn(w, rng);
            w.srv.settle(&mut w.comp);
        }
        host.turn(w, rng);
    }));
    let panics = take_panics();
    match r {
        Ok(()) => out.caught = panics,
        Err(_) => {
            let mut p = panics;
            out.escaped = p.pop().or(Some("<no message>".into()));
            out.caught = p;
        }
    }
    if out.escaped.is_none() {
        out.leftovers = leftovers(w, c);
    }
    out.elapsed = t0.elapsed();
    out.peak_bytes = alloc_peak().saturating_sub(base);
    out
}

/// Builds one input from `rng`: (messages, mode).
pub(super) fn make_input(rng: &mut Rng) -> (Vec<Msg>, u8, HashSet<u32>) {
    let mut g = Gen::new();
    g.calm = [1, 4, 16, 64, 256][rng.below(5)];
    if let Ok(c) = std::env::var("WL_FUZZ_CALM") {
        g.calm = c.parse().unwrap_or(g.calm);
    }
    let mut msgs = g.prologue(rng);
    let mut mode = match rng.below(10) {
        0..=5 => 0u8,
        6..=8 => 1,
        _ => 2,
    };
    if let Ok(m) = std::env::var("WL_FUZZ_MODE") {
        mode = m.parse().unwrap_or(mode);
    }
    if mode != 2 {
        let n = [8, 32, 96, 200][rng.below(4)];
        for _ in 0..n {
            if g.calm > 1 && rng.chance(1, 5) {
                msgs.extend(g.recipe(rng));
            } else if let Some(m) = g.request(rng) {
                msgs.push(m);
            }
        }
    }
    let xdg = g
        .objs
        .iter()
        .filter(|o| o.iface.name == "xdg_surface")
        .map(|o| o.id)
        .collect();
    (msgs, mode, xdg)
}

/// Normalizes a panic record to its site (file:line), for grouping.
fn site(p: &str) -> String {
    p.split(": ").next().unwrap_or(p).to_string()
}

/// A watchdog: aborts the process (after printing which input) if one input runs for too long.
pub(super) struct Watchdog {
    stop: Arc<AtomicBool>,
    pub beat: Arc<AtomicU64>,
}
impl Watchdog {
    pub fn start(label: String, budget: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let beat = Arc::new(AtomicU64::new(0));
        let (s, b) = (stop.clone(), beat.clone());
        let t0 = Instant::now();
        let last = Arc::new(Mutex::new((0u64, Instant::now())));
        std::thread::spawn(move || {
            let _ = t0;
            while !s.load(Ordering::Relaxed) {
                std::thread::park_timeout(Duration::from_millis(250));
                let now = b.load(Ordering::Relaxed);
                let mut l = last.lock().unwrap();
                if now != l.0 {
                    *l = (now, Instant::now());
                } else if l.1.elapsed() > budget {
                    eprintln!("WATCHDOG {label}: input {now} ran past {budget:?}; aborting");
                    std::process::abort();
                }
            }
        });
        Self { stop, beat }
    }
}
impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| match v.strip_prefix("0x") {
            Some(h) => u64::from_str_radix(h, 16).ok(),
            None => v.parse().ok(),
        })
        .unwrap_or(default)
}

#[test]
fn fuzz_wayland_server() {
    install_panic_recorder();
    let iters = env_u64("WL_FUZZ_ITERS", 4000);
    let seed = env_u64("WL_FUZZ_SEED", 0x005e_ed0f_f00d);
    let strict = std::env::var("WL_FUZZ_REPORT_ONLY").is_err();
    println!("fuzz_wayland_server: seed {seed:#x}, {iters} inputs");
    let wd = Watchdog::start(format!("seed {seed:#x}"), Duration::from_secs(10));
    let mut w = World::new();
    let mut host = HostSim::default();
    let mut escaped: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    let mut caught: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    let mut leaks: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    let mut slow: Vec<(u64, Duration)> = Vec::new();
    let mut big: Vec<(u64, usize)> = Vec::new();
    let (mut msgs_total, mut bytes_total) = (0usize, 0usize);
    let mut kills_all: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_all: BTreeMap<String, usize> = BTreeMap::new();
    let t0 = Instant::now();
    for i in 0..iters {
        wd.beat.store(i, Ordering::Relaxed);
        // Each input is reproducible on its own from (seed, i).
        let input_seed = seed ^ (i.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut r = Rng::new(input_seed);
        let input = make_input(&mut r);
        msgs_total += input.0.len();
        bytes_total += input.0.iter().map(|m| m.0.len()).sum::<usize>();
        set_fuzzing(true);
        let o = run_input(&mut w, &mut host, &mut r, input);
        set_fuzzing(false);
        for p in &o.caught {
            caught.entry(p.clone()).or_insert((0, input_seed)).0 += 1;
        }
        if let Some(p) = &o.escaped {
            escaped.entry(p.clone()).or_insert((0, input_seed)).0 += 1;
            // The server's state is unknown after an escape: start over.
            w = World::new();
            for (k, n) in std::mem::take(&mut host.kills) {
                *kills_all.entry(k).or_default() += n;
            }
            for (k, n) in std::mem::take(&mut host.seen) {
                *seen_all.entry(k).or_default() += n;
            }
            host = HostSim::default();
        }
        for l in &o.leftovers {
            leaks.entry(l.clone()).or_insert((0, input_seed)).0 += 1;
        }
        if o.elapsed > Duration::from_millis(500) {
            slow.push((input_seed, o.elapsed));
        }
        if o.peak_bytes > 512 << 20 {
            big.push((input_seed, o.peak_bytes));
        }
        // A long-lived server: rebuild only now and then.
        if i % 2000 == 1999 {
            w = World::new();
            for (k, n) in std::mem::take(&mut host.kills) {
                *kills_all.entry(k).or_default() += n;
            }
            for (k, n) in std::mem::take(&mut host.seen) {
                *seen_all.entry(k).or_default() += n;
            }
            host = HostSim::default();
        }
    }
    drop(wd);
    println!(
        "fuzz_wayland_server: {iters} inputs, {msgs_total} requests, {bytes_total} bytes in {:?}",
        t0.elapsed()
    );
    let mut by_site: BTreeMap<String, usize> = BTreeMap::new();
    for (p, (n, s)) in &escaped {
        println!("ESCAPED x{n} (first input seed {s:#x}): {p}");
    }
    for (p, (n, s)) in &caught {
        *by_site.entry(site(p)).or_default() += n;
        println!("caught  x{n} (first input seed {s:#x}): {p}");
    }
    for (l, (n, s)) in &leaks {
        println!("LEFTOVER x{n} (first input seed {s:#x}): {l}");
    }
    for (s, d) in slow.iter().take(10) {
        println!("SLOW input seed {s:#x}: {d:?}");
    }
    for (s, b) in big.iter().take(10) {
        println!("BIG input seed {s:#x}: peak {} MiB", b >> 20);
    }
    for (k, n) in std::mem::take(&mut host.kills) {
        *kills_all.entry(k).or_default() += n;
    }
    for (k, n) in std::mem::take(&mut host.seen) {
        *seen_all.entry(k).or_default() += n;
    }
    println!("compositor events seen: {seen_all:?}");
    let mut kills: Vec<_> = kills_all.iter().collect();
    kills.sort_by_key(|k| std::cmp::Reverse(*k.1));
    for (why, n) in kills.iter().take(25) {
        println!("kill x{n}: {why}");
    }
    if strict {
        assert!(
            escaped.is_empty(),
            "panics escaped the server: {:?}",
            escaped.keys()
        );
        // A handler that panics costs its client the connection and leaves its state half
        // changed; state left for a client that is gone is held for the life of the server.
        // Neither was reported by 340,000 inputs on two seeds when this was made a failure.
        assert!(
            caught.is_empty(),
            "handlers panicked (each cut its client off): {:?}",
            caught.keys()
        );
        assert!(
            leaks.is_empty(),
            "state left behind for clients that are gone: {:?}",
            leaks.keys()
        );
        assert!(big.is_empty(), "inputs over the memory bound: {big:?}");
    }
}
