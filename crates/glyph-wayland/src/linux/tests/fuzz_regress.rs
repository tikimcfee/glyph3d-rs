//! Minimised findings of the Wayland server fuzz pass (`fuzz.rs`), one test per finding. Each
//! fails on the code it was found in and says what a fix has to hold.
use super::fuzz::*;
use crate::linux::core::ClientId;
use crate::linux::proto::*;
use crate::linux::schema::Interface;
use crate::linux::wire::*;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

/// A scripted client: encodes requests into one byte stream (fds alongside), sent in one go.
struct Script {
    ifaces: HashMap<u32, &'static Interface>,
    next: u32,
    bytes: Vec<u8>,
    fds: Vec<OwnedFd>,
}
impl Script {
    fn new() -> Self {
        let mut ifaces = HashMap::new();
        ifaces.insert(1, &wl_display::INTERFACE);
        Self {
            ifaces,
            next: 2,
            bytes: Vec::new(),
            fds: Vec::new(),
        }
    }
    fn id(&mut self, i: &'static Interface) -> u32 {
        let id = self.next;
        self.next += 1;
        self.ifaces.insert(id, i);
        id
    }
    fn req(&mut self, id: u32, op: u16, args: Vec<Value>) {
        let iface = self.ifaces[&id];
        let mut fds = Vec::new();
        self.bytes
            .extend(encode(id, op, iface.requests[op as usize].args, args, &mut fds).unwrap());
        self.fds.extend(fds);
    }
    fn new_id(&mut self, parent: u32, op: u16, i: &'static Interface, rest: Vec<Value>) -> u32 {
        let id = self.id(i);
        let mut a = vec![Value::NewId(id)];
        a.extend(rest);
        self.req(parent, op, a);
        id
    }
    /// registry.bind of global `name` (see `GLOBALS`) at `version`.
    fn bind(&mut self, reg: u32, name: u32, version: u32) -> u32 {
        let (iname, _) = GLOBALS[name as usize - 1];
        let i = crate::linux::schema::find(iname).unwrap();
        let id = self.id(i);
        self.req(
            reg,
            wl_registry::REQ_BIND,
            vec![
                Value::Uint(name),
                Value::NewIdDyn {
                    interface: iname.into(),
                    version,
                    id,
                },
            ],
        );
        id
    }
    fn registry(&mut self) -> u32 {
        self.new_id(
            1,
            wl_display::REQ_GET_REGISTRY,
            &wl_registry::INTERFACE,
            vec![],
        )
    }
    /// Sends everything queued so far, pumping the server whenever the socket is full.
    fn flush(&mut self, w: &mut World, s: &UnixStream) {
        let bytes = std::mem::take(&mut self.bytes);
        let mut fds = std::mem::take(&mut self.fds);
        let mut off = 0;
        while off < bytes.len() {
            let take: Vec<OwnedFd> = fds.drain(..fds.len().min(28)).collect();
            let n = send_with_fds(s, &bytes[off..], &take);
            if n == 0 {
                fds.splice(0..0, take);
                w.srv.run_once(&mut w.comp, 0).unwrap();
                w.srv.settle(&mut w.comp);
            }
            off += n;
        }
    }
}

fn pump(w: &mut World) {
    for _ in 0..4 {
        w.srv.run_once(&mut w.comp, 0).unwrap();
        w.srv.settle(&mut w.comp);
    }
}

/// A client with a mapped toplevel (configure acked), and what it bound.
struct App {
    c: ClientId,
    s: UnixStream,
    sc: Script,
    reg: u32,
    surf: u32,
}
fn app(w: &mut World) -> App {
    let (c, s) = w.connect();
    let mut sc = Script::new();
    let reg = sc.registry();
    let comp = sc.bind(reg, 1, 6);
    let wm = sc.bind(reg, 4, 6);
    let surf = sc.new_id(
        comp,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let xdg = sc.new_id(
        wm,
        xdg_wm_base::REQ_GET_XDG_SURFACE,
        &xdg_surface::INTERFACE,
        vec![Value::Object(surf)],
    );
    sc.new_id(
        xdg,
        xdg_surface::REQ_GET_TOPLEVEL,
        &xdg_toplevel::INTERFACE,
        vec![],
    );
    sc.req(surf, wl_surface::REQ_COMMIT, vec![]);
    sc.flush(w, &s);
    pump(w);
    // ack the initial configure: read the serial off the socket
    let mut buf = Vec::new();
    drain_client_into(&s, &mut buf);
    let mut at = 0;
    let mut serial = None;
    while let Some((id, op, size)) = peek_header(&buf[at..]) {
        if id == xdg && op == xdg_surface::EVT_CONFIGURE {
            serial = Some(u32::from_ne_bytes(buf[at + 8..at + 12].try_into().unwrap()));
        }
        at += size;
    }
    sc.req(
        xdg,
        xdg_surface::REQ_ACK_CONFIGURE,
        vec![Value::Uint(serial.expect("configure"))],
    );
    sc.flush(w, &s);
    pump(w);
    assert!(w.srv.core.has_client(c));
    App {
        c,
        s,
        sc,
        reg,
        surf,
    }
}

fn kills(w: &mut World) -> Vec<String> {
    w.srv.core.killed.drain(..).map(|k| k.2).collect()
}

/// Finding: every shm commit copies the whole buffer into a `UiEvent::Commit`, and nothing
/// bounds how many the compositor holds before the host drains them. One wakeup reads up to
/// 256 KiB from a client; an attach+commit pair is 28 bytes, so a single write from any local
/// app queues ~9,000 full-frame copies (4096x4096: 64 MiB each) before `take_events` runs.
/// The host coalesces to the newest frame per surface only after that. A fix holds the copies
/// a wakeup may queue to a small multiple of one frame per surface (or copies at drain time).
#[test]
fn commit_flood_queues_a_full_frame_copy_per_commit() {
    let mut w = World::new();
    let (c, s) = w.connect();
    let mut sc = Script::new();
    let reg = sc.registry();
    let comp = sc.bind(reg, 1, 6);
    let shm = sc.bind(reg, 3, 1);
    let surf = sc.new_id(
        comp,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let (wd, ht) = (256i32, 256i32);
    let frame = (wd * ht * 4) as usize;
    let pool = sc.new_id(
        shm,
        wl_shm::REQ_CREATE_POOL,
        &wl_shm_pool::INTERFACE,
        vec![
            Value::Fd(memfd(frame as u64, None)),
            Value::Int(frame as i32),
        ],
    );
    let buf = sc.new_id(
        pool,
        wl_shm_pool::REQ_CREATE_BUFFER,
        &wl_buffer::INTERFACE,
        vec![
            Value::Int(0),
            Value::Int(wd),
            Value::Int(ht),
            Value::Int(wd * 4),
            Value::Uint(0),
        ],
    );
    sc.flush(&mut w, &s);
    pump(&mut w);
    w.comp.take_events();
    let commits = 400usize;
    for _ in 0..commits {
        sc.req(
            surf,
            wl_surface::REQ_ATTACH,
            vec![Value::Object(buf), Value::Int(0), Value::Int(0)],
        );
        sc.req(surf, wl_surface::REQ_COMMIT, vec![]);
    }
    let wire = sc.bytes.len();
    sc.flush(&mut w, &s);
    let base = alloc_mark();
    // One wakeup of the server thread, as `host.rs::run` sees it, before `take_events`.
    w.srv.run_once(&mut w.comp, 0).unwrap();
    let held = alloc_peak() - base;
    let queued = w.comp.take_events().len();
    assert!(w.srv.core.has_client(c));
    println!(
        "{commits} commits ({wire} bytes on the wire) -> {queued} events, {} MiB held by one wakeup \
         (worst case: 256 KiB / 28 B = {} commits x 64 MiB at 4096x4096)",
        held >> 20,
        (256 << 10) / 28
    );
    assert!(
        held < 8 * frame,
        "one wakeup held {} MiB of frame copies for {wire} bytes from the client",
        held >> 20
    );
}

/// Finding: `wl_data_source.offer` appends to the source's mime list with no cap (memory grows
/// with what the client sends, ~4 KiB per request), and every keyboard focus change replays the
/// whole list to the newly focused client. Past 4 MiB in one burst its output queue overflows
/// and the server disconnects that client: app A's clipboard costs app B its connection.
/// (Offers after `set_selection` are taken too, so A itself never hears the long list.)
#[test]
fn huge_mime_list_disconnects_the_next_focused_app() {
    let mut w = World::new();
    let mut a = app(&mut w);
    let mut b = app(&mut w);
    for x in [&mut a, &mut b] {
        let seat = x.sc.bind(x.reg, 5, 8);
        let ddm = x.sc.bind(x.reg, 7, 3);
        x.sc.new_id(
            ddm,
            wl_data_device_manager::REQ_GET_DATA_DEVICE,
            &wl_data_device::INTERFACE,
            vec![Value::Object(seat)],
        );
        x.sc.flush(&mut w, &x.s);
    }
    pump(&mut w);
    // A has the keyboard and sets a selection offering 1,100 long mime types (~4.4 MiB).
    let core = &mut w.srv.core;
    w.comp.keyboard_focus(core, Some((a.c, a.surf)));
    let ddm =
        a.sc.ifaces
            .iter()
            .find(|(_, i)| i.name == "wl_data_device_manager")
            .map(|(&k, _)| k)
            .unwrap();
    let dev =
        a.sc.ifaces
            .iter()
            .find(|(_, i)| i.name == "wl_data_device")
            .map(|(&k, _)| k)
            .unwrap();
    let src = a.sc.new_id(
        ddm,
        wl_data_device_manager::REQ_CREATE_DATA_SOURCE,
        &wl_data_source::INTERFACE,
        vec![],
    );
    // Set with one type (A hears its own selection fine), then keep offering: nothing stops it.
    a.sc.req(
        src,
        wl_data_source::REQ_OFFER,
        vec![Value::Str(Some("text/plain".into()))],
    );
    a.sc.req(
        dev,
        wl_data_device::REQ_SET_SELECTION,
        vec![Value::Object(src), Value::Uint(0)],
    );
    for i in 0..1100 {
        let mime = format!("application/x-{i:06}-{}", "m".repeat(4000));
        a.sc.req(src, wl_data_source::REQ_OFFER, vec![Value::Str(Some(mime))]);
    }
    let base = alloc_mark();
    a.sc.flush(&mut w, &a.s);
    pump(&mut w);
    let retained = crate::linux::tests::fuzz::alloc_peak() - base;
    drain_client(&a.s);
    drain_client(&b.s);
    let ka = kills(&mut w);
    assert!(ka.is_empty(), "{ka:?}");
    assert!(
        matches!(w.comp.boards[0].source, Some(crate::linux::compositor::data::Source::Client(c, _)) if c == a.c),
        "A's selection is not set"
    );
    // B, which did nothing but exist, gets the keyboard.
    let core = &mut w.srv.core;
    w.comp.keyboard_focus(core, Some((b.c, b.surf)));
    w.srv.settle(&mut w.comp);
    let k = kills(&mut w);
    println!(
        "A's source holds ~{} MiB of mime strings; kills after focusing B: {k:?}",
        retained >> 20
    );
    assert!(
        w.srv.core.has_client(b.c),
        "client B was disconnected because of client A's selection: {k:?}"
    );
}

/// Finding: each `set_selection` by the focused client spawns a `wayland-selection-read` thread
/// (and a pipe) that blocks until the client writes or closes, up to 5 s; nothing bounds how
/// many run at once. A focused app sending create_data_source + offer + set_selection (60
/// bytes) in a loop gets ~4,000 threads per 256 KiB wakeup, each reading up to 64 MiB.
/// `wl_data_offer.receive` of a host selection does the same with a writer thread per request.
#[test]
fn selection_requests_spawn_one_blocked_thread_each() {
    let mut w = World::new();
    w.comp
        .set_selection_reader(std::sync::Arc::new(|_, _, _| {}));
    let mut a = app(&mut w);
    let seat = a.sc.bind(a.reg, 5, 8);
    let ddm = a.sc.bind(a.reg, 7, 3);
    let dev = a.sc.new_id(
        ddm,
        wl_data_device_manager::REQ_GET_DATA_DEVICE,
        &wl_data_device::INTERFACE,
        vec![Value::Object(seat)],
    );
    a.sc.flush(&mut w, &a.s);
    pump(&mut w);
    let core = &mut w.srv.core;
    w.comp.keyboard_focus(core, Some((a.c, a.surf)));
    let before = selection_threads();
    let n = 64;
    for _ in 0..n {
        let src = a.sc.new_id(
            ddm,
            wl_data_device_manager::REQ_CREATE_DATA_SOURCE,
            &wl_data_source::INTERFACE,
            vec![],
        );
        a.sc.req(
            src,
            wl_data_source::REQ_OFFER,
            vec![Value::Str(Some("text/plain;charset=utf-8".into()))],
        );
        a.sc.req(
            dev,
            wl_data_device::REQ_SET_SELECTION,
            vec![Value::Object(src), Value::Uint(0)],
        );
    }
    a.sc.flush(&mut w, &a.s);
    w.srv.run_once(&mut w.comp, 0).unwrap();
    w.srv.settle(&mut w.comp);
    let during = selection_threads();
    // closing the client closes the pipes' write ends; the readers then end
    drop(a.s);
    pump(&mut w);
    println!(
        "selection reader threads: before {before}, after {n} set_selection requests {during}"
    );
    assert!(
        during.saturating_sub(before) <= 2,
        "{} selection threads alive for one client's {n} requests",
        during - before
    );
}

/// The events in `bytes` (what the server sent a client) with this opcode, as the ids of the
/// objects they are on, in order.
fn events_with_opcode(bytes: &[u8], opcode: u16, on: &[u32]) -> Vec<u32> {
    let mut found = Vec::new();
    let mut at = 0usize;
    while at + 8 <= bytes.len() {
        let word = |i: usize| u32::from_ne_bytes(bytes[i..i + 4].try_into().unwrap());
        let (object, head) = (word(at), word(at + 4));
        let size = (head >> 16) as usize;
        if head as u16 == opcode && on.contains(&object) {
            found.push(object);
        }
        if size < 8 {
            break;
        }
        at += size;
    }
    found
}

/// A focused client with a data device, ready to set selections: `(app, manager, device)`.
fn selecting_app(w: &mut World) -> (App, u32, u32) {
    w.comp
        .set_selection_reader(std::sync::Arc::new(|_, _, _| {}));
    let mut a = app(w);
    let seat = a.sc.bind(a.reg, 5, 8);
    let ddm = a.sc.bind(a.reg, 7, 3);
    let dev = a.sc.new_id(
        ddm,
        wl_data_device_manager::REQ_GET_DATA_DEVICE,
        &wl_data_device::INTERFACE,
        vec![Value::Object(seat)],
    );
    a.sc.flush(w, &a.s);
    pump(w);
    let core = &mut w.srv.core;
    w.comp.keyboard_focus(core, Some((a.c, a.surf)));
    w.srv.settle(&mut w.comp);
    drain_client(&a.s);
    (a, ddm, dev)
}

/// Queues the requests of one new selection offering plain text; returns its source.
fn select_text(a: &mut App, ddm: u32, dev: u32) -> u32 {
    let src = a.sc.new_id(
        ddm,
        wl_data_device_manager::REQ_CREATE_DATA_SOURCE,
        &wl_data_source::INTERFACE,
        vec![],
    );
    a.sc.req(
        src,
        wl_data_source::REQ_OFFER,
        vec![Value::Str(Some("text/plain;charset=utf-8".into()))],
    );
    a.sc.req(
        dev,
        wl_data_device::REQ_SET_SELECTION,
        vec![Value::Object(src), Value::Uint(0)],
    );
    src
}

/// A client can set selections as fast as it can write. Of a burst that arrives in one pass,
/// only the selection standing at its end is asked for its text: each one asked is a pipe and
/// a thread reading it for up to five seconds.
#[test]
fn a_burst_of_selections_asks_for_the_text_of_the_last_alone() {
    let mut w = World::new();
    let (mut a, ddm, dev) = selecting_app(&mut w);
    let sources: Vec<u32> = (0..64).map(|_| select_text(&mut a, ddm, dev)).collect();
    a.sc.flush(&mut w, &a.s);
    w.srv.run_once(&mut w.comp, 0).unwrap();
    let (mut bytes, mut pipes) = (Vec::new(), Vec::new());
    drain_client_with_fds(&a.s, &mut bytes, &mut pipes);
    let asked = events_with_opcode(&bytes, wl_data_source::EVT_SEND, &sources);
    assert_eq!(
        asked,
        [*sources.last().unwrap()],
        "{} selections were asked for their text ({} pipes sent)",
        asked.len(),
        pipes.len()
    );
    drop(a.s);
    pump(&mut w);
}

/// One selection per pass, by a client that never writes its text: the read of each ends when
/// the next begins (its pipe loses its reader), and only the newest is still being read. Left
/// to themselves the reads end after five seconds each.
#[test]
fn a_newer_selection_ends_the_read_of_the_one_before() {
    // Whether the pipe behind this write end has lost its reader, within two seconds.
    fn reader_gone(pipe: &OwnedFd) -> bool {
        use crate::linux::sys::{poll, pollfd};
        use std::os::fd::AsRawFd;
        // A pipe's write end polls `POLLERR` once nobody holds its read end.
        const POLLERR: i16 = 0x0008;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let mut pfd = pollfd {
                fd: pipe.as_raw_fd(),
                events: 0,
                revents: 0,
            };
            // SAFETY: `pfd` is one live pollfd.
            let n = unsafe { poll(&mut pfd, 1, 20) };
            if n > 0 && pfd.revents & POLLERR != 0 {
                return true;
            }
            if std::time::Instant::now() >= until {
                return false;
            }
        }
    }

    let mut w = World::new();
    let (mut a, ddm, dev) = selecting_app(&mut w);
    let mut pipes: Vec<OwnedFd> = Vec::new();
    for round in 0..6 {
        select_text(&mut a, ddm, dev);
        a.sc.flush(&mut w, &a.s);
        w.srv.run_once(&mut w.comp, 0).unwrap();
        let mut bytes = Vec::new();
        drain_client_with_fds(&a.s, &mut bytes, &mut pipes);
        assert_eq!(pipes.len(), round + 1, "one pipe for each selection");
        if round > 0 {
            assert!(
                reader_gone(&pipes[round - 1]),
                "selection {} is still being read after selection {round} replaced it",
                round - 1
            );
        }
    }
    // The newest is being read: its pipe takes a write (one with no reader refuses it).
    let newest = std::fs::File::from(pipes.pop().expect("a pipe"));
    assert!(
        std::io::Write::write(&mut &newest, b"text").is_ok(),
        "the newest selection is not being read"
    );
    drop(a.s);
    pump(&mut w);
}

fn selection_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .filter(|c| c.starts_with("wayland-selecti"))
        .count()
}

/// Finding: `wl_output` binds are recorded in `Compositor::outputs` and never removed, not on
/// `wl_output.release` and not when the client disconnects. Every app launch adds entries for
/// the life of Stage, each output size or scale change sends to all of them, and a client
/// looping bind+release grows the list without bound.
#[test]
fn wl_output_entries_outlive_release_and_disconnect() {
    let mut w = World::new();
    let (c, s) = w.connect();
    let mut sc = Script::new();
    let reg = sc.registry();
    for _ in 0..500 {
        let o = sc.bind(reg, 6, 3);
        sc.req(o, wl_output::REQ_RELEASE, vec![]);
    }
    sc.flush(&mut w, &s);
    pump(&mut w);
    let live = w.comp.outputs.len();
    drop(s);
    pump(&mut w);
    assert!(!w.srv.core.has_client(c));
    println!(
        "outputs entries: {live} after 500 bind+release, {} after disconnect",
        w.comp.outputs.len()
    );
    assert!(
        w.comp.outputs.is_empty(),
        "{} wl_output entries left for a gone client",
        w.comp.outputs.len()
    );
}

/// A client may bind `wl_output` as often as it has object ids (65,536). Each bind used to
/// walk every object of every client for the binder's surfaces, and (once bindings were
/// dropped with their objects) each binding dropped at a disconnect walked every binding:
/// 60,000 of them took 5 s to bind and 0.4 s to drop in a release build, on the thread every
/// client shares. The bound here is on a stall, not on speed: in a build like this one the
/// binds took 15 s and the drop 12.7 s, and take a third of a second together now.
#[test]
fn a_client_with_every_output_binding_it_can_hold_stalls_nobody() {
    let mut w = World::new();
    let (c, s) = w.connect();
    let mut sc = Script::new();
    let reg = sc.registry();
    let comp = sc.bind(reg, 1, 6);
    sc.new_id(
        comp,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    sc.flush(&mut w, &s);
    pump(&mut w);
    drain_client(&s);

    const BINDINGS: usize = 60_000;
    let binding = std::time::Instant::now();
    for _ in 0..BINDINGS / 2000 {
        for _ in 0..2000 {
            sc.bind(reg, 6, 3);
        }
        sc.flush(&mut w, &s);
        pump(&mut w);
        drain_client(&s);
    }
    let bound = binding.elapsed();
    assert!(w.srv.core.has_client(c));
    assert_eq!(w.comp.outputs.len(), BINDINGS);

    drop(s);
    let leaving = std::time::Instant::now();
    pump(&mut w);
    let gone = leaving.elapsed();
    assert!(!w.srv.core.has_client(c));
    assert!(w.comp.outputs.is_empty() && w.comp.surfaces.is_empty());
    println!("{BINDINGS} wl_output bindings: bound in {bound:?}, dropped in {gone:?}");
    assert!(
        bound < std::time::Duration::from_secs(10),
        "binding took {bound:?}"
    );
    assert!(
        gone < std::time::Duration::from_secs(3),
        "the disconnect took {gone:?}"
    );
}

/// Finding: `wl_subsurface.place_above` naming the subsurface's own surface removes it from the
/// parent's pending stack and then inserts past the end, a panic that `Core::dispatch` turns into
/// "internal server error" (with the parent's stack already changed). It is a protocol error
/// (`bad_surface`: not a sibling).
#[test]
fn subsurface_place_above_itself_is_a_protocol_error() {
    install_panic_recorder();
    let mut w = World::new();
    let (c, s) = w.connect();
    let mut sc = Script::new();
    let reg = sc.registry();
    let comp = sc.bind(reg, 1, 6);
    let subc = sc.bind(reg, 2, 1);
    let parent = sc.new_id(
        comp,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let child = sc.new_id(
        comp,
        wl_compositor::REQ_CREATE_SURFACE,
        &wl_surface::INTERFACE,
        vec![],
    );
    let sub = sc.new_id(
        subc,
        wl_subcompositor::REQ_GET_SUBSURFACE,
        &wl_subsurface::INTERFACE,
        vec![Value::Object(child), Value::Object(parent)],
    );
    sc.req(
        sub,
        wl_subsurface::REQ_PLACE_ABOVE,
        vec![Value::Object(child)],
    );
    sc.flush(&mut w, &s);
    set_fuzzing(true);
    pump(&mut w);
    set_fuzzing(false);
    let panics = take_panics();
    let k = kills(&mut w);
    let _ = c;
    assert!(
        panics.is_empty(),
        "handler panicked: {panics:?} (client told: {k:?})"
    );
}
