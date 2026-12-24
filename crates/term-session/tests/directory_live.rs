//! `TerminalDirectory` against a real `g3d-termd` in private scratch directories.
//!
//! Every wait blocks on the directory's `wake` (a channel) and re-reads the snapshot: no sleeps.
//! Daemons started here are stopped by the pid in their lock file when the scratch drops.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;

use term_session::{
    Capture, CaptureFormat, HubOptions, NsState, Snapshot, SpawnOptions, Target, TerminalDirectory,
    Ticket,
};
use termd_client::{find_termd, subscribe_raw, ConnectOptions, Create, Event, Role, Termd};

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Option<Self> {
        if let Err(err) = find_termd() {
            eprintln!("skipping: no g3d-termd ({err})");
            return None;
        }
        let dir = PathBuf::from(format!("/tmp/g3d-dir-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        Some(Self { dir })
    }

    fn target(&self, ns: &str) -> Target {
        Target::namespace_in(&self.dir, ns)
    }

    /// Starts the namespace's daemon and returns once it listens (`--daemon` alone can return
    /// before the socket is bound).
    fn start(&self, ns: &str) {
        Termd::connect_or_start_with(
            &self.target(ns),
            "directory-test",
            ConnectOptions::default(),
            Box::new(|| {}),
        )
        .unwrap();
    }

    fn client(&self, ns: &str) -> Termd {
        Termd::connect(&self.target(ns), "directory-test", Box::new(|| {})).unwrap()
    }

    fn holder_pids(&self) -> Vec<i32> {
        std::fs::read_dir(&self.dir)
            .unwrap()
            .filter_map(|e| {
                let path = e.ok()?.path();
                path.to_str()?.ends_with(".sock.lock").then_some(path)
            })
            .filter_map(|lock| std::fs::read_to_string(lock).ok()?.trim().parse().ok())
            .filter(|pid: &i32| *pid > 1)
            .collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for pid in self.holder_pids() {
            stop_and_wait(pid);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Stops a holder this test started (its pid from its lock file) and waits for it to exit, so
/// it writes no last log line into a directory removed under it.
fn stop_and_wait(pid: i32) {
    let exit = Exit::of(pid);
    // SAFETY: kill(2) on a pid read from our scratch lock file.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    exit.wait();
}

/// The child processes of `pid` (a holder's brain).
fn children(pid: i32) -> Vec<i32> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("children")).ok())
        .flat_map(|list| {
            list.split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect::<Vec<i32>>()
        })
        .collect()
}

/// A pidfd on a holder this test started, opened while it runs.
struct Exit(Option<OwnedFd>);

impl Exit {
    fn of(pid: i32) -> Self {
        // SAFETY: pidfd_open(2) on a pid read from our scratch lock file.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as libc::c_int;
        // SAFETY: a non-negative return is a new fd that only this value owns.
        Self((fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Returns once the process has exited (a pidfd becomes readable then); at once if it had
    /// already gone when the pidfd was opened.
    fn wait(self) {
        let Some(fd) = self.0 else { return };
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll(2) on one valid pollfd that outlives the call.
        unsafe {
            libc::poll(&mut pfd, 1, -1);
        }
    }
}

/// A directory whose wakes land on a channel.
fn directory() -> (TerminalDirectory, Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let dir = TerminalDirectory::new(
        HubOptions {
            client_name: "directory-test".into(),
            ..HubOptions::default()
        },
        Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        }),
    );
    (dir, rx)
}

fn until(
    dir: &TerminalDirectory,
    wakes: &Receiver<()>,
    what: &str,
    pred: impl Fn(&Snapshot) -> bool,
) -> Arc<Snapshot> {
    loop {
        let snap = dir.snapshot();
        if pred(&snap) {
            return snap;
        }
        wakes
            .recv()
            .unwrap_or_else(|_| panic!("directory gone waiting for {what}"));
    }
}

fn state<'a>(snap: &'a Snapshot, target: &Target) -> Option<&'a NsState> {
    snap.namespaces.get(target)
}

fn is_down(snap: &Snapshot, target: &Target) -> bool {
    matches!(state(snap, target), Some(NsState::Down(_)))
}

fn ids(snap: &Snapshot, target: &Target) -> Option<Vec<String>> {
    match state(snap, target)? {
        NsState::Live(terms) => Some(terms.iter().map(|t| t.id.clone()).collect()),
        _ => None,
    }
}

fn done(
    dir: &TerminalDirectory,
    wakes: &Receiver<()>,
    ticket: Ticket,
) -> Result<term_session::TerminalSession, String> {
    loop {
        if let Some(d) = dir.take_done().into_iter().find(|d| d.ticket == ticket) {
            return d.result;
        }
        wakes.recv().expect("directory gone waiting for a job");
    }
}

fn create(client: &Termd, id: &str, argv: &[&str]) {
    client
        .create(&Create {
            id: id.into(),
            argv: Some(argv.iter().map(|s| (*s).to_owned()).collect()),
            cols: 80,
            rows: 24,
            cwd: None,
            env: None,
            env_base: None,
            if_exists: None,
            scrollback_bytes: None,
            colors: None,
            cell_px: None,
            label: None,
        })
        .unwrap();
}

#[test]
fn missing_then_live_empty_then_others_terminals_then_down_and_back() {
    let Some(scratch) = Scratch::new("life") else {
        return;
    };
    let t = scratch.target("life");
    let (dir, wakes) = directory();

    // No daemon: down, with no terminals.
    dir.watch(&t);
    until(&dir, &wakes, "down", |s| is_down(s, &t));

    // It appears: live and empty, which is not down.
    scratch.start("life");
    let snap = until(&dir, &wakes, "live", |s| ids(s, &t).is_some());
    assert_eq!(state(&snap, &t), Some(&NsState::Live(Vec::new())));

    // Another client creates and kills a terminal: the list follows, no refresh asked.
    let other = scratch.client("life");
    create(&other, "x1", &["/bin/sh", "-c", "exec cat"]);
    until(&dir, &wakes, "x1 listed", |s| {
        ids(s, &t) == Some(vec!["x1".into()])
    });
    other.kill("x1").unwrap();
    until(&dir, &wakes, "x1 gone", |s| ids(s, &t) == Some(Vec::new()));

    // The daemon leaves: down. It comes back: live again, on its own. The next daemon starts
    // once the old one has exited: a dial while it is still exiting is reset.
    let exit = Exit::of(scratch.holder_pids()[0]);
    other.stop().unwrap();
    drop(other);
    until(&dir, &wakes, "down after stop", |s| is_down(s, &t));
    exit.wait();
    scratch.start("life");
    until(&dir, &wakes, "live again", |s| ids(s, &t).is_some());
}

#[test]
fn spawn_into_a_down_namespace_starts_it_and_attach_works() {
    let Some(scratch) = Scratch::new("spawn") else {
        return;
    };
    let t = scratch.target("spawn");
    let (dir, wakes) = directory();
    dir.watch(&t);
    until(&dir, &wakes, "down", |s| is_down(s, &t));

    let ticket = dir.spawn(&t, SpawnOptions::shell("s1", 80, 24));
    let session = done(&dir, &wakes, ticket).expect("spawn starts the daemon");
    assert_eq!(session.id(), "s1");
    until(&dir, &wakes, "s1 listed", |s| {
        ids(s, &t) == Some(vec!["s1".into()])
    });

    // A terminal another client made and owns: attach is let in (as attach, or as watch).
    let other = scratch.client("spawn");
    create(&other, "o1", &["/bin/sh", "-c", "exec cat"]);
    other
        .subscribe_with(&subscribe_raw("o1", Role::Own))
        .unwrap();
    let ticket = dir.attach(&t, "o1");
    assert_eq!(done(&dir, &wakes, ticket).expect("attach").id(), "o1");
    let missing = dir.attach(&t, "nope");
    assert!(done(&dir, &wakes, missing).is_err());

    dir.kill(&t, "s1").unwrap();
    until(&dir, &wakes, "s1 killed", |s| {
        ids(s, &t) == Some(vec!["o1".into()])
    });
    assert_eq!(scratch.holder_pids().len(), 1);
}

/// A `g3d-termd --daemon` that fails ends the spawn at once, with its exit status and the first
/// line of its stderr; the namespace stays down instead of waiting for a socket.
#[test]
fn a_daemon_that_fails_to_start_ends_the_spawn_with_its_error() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir_path = PathBuf::from(format!("/tmp/g3d-dir-faildaemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_path);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir_path)
        .unwrap();
    let bin = dir_path.join("fake-termd");
    std::fs::write(
        &bin,
        "#!/bin/sh\n\necho 'g3d-termd: the fake daemon broke' >&2\necho 'second line' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();

    let (tx, wakes) = mpsc::channel();
    let tx = Mutex::new(tx);
    let dir = TerminalDirectory::new(
        HubOptions {
            client_name: "directory-test".into(),
            connect: ConnectOptions {
                termd_bin: Some(bin),
                ..ConnectOptions::default()
            },
            ..HubOptions::default()
        },
        Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        }),
    );
    let t = Target::namespace_in(&dir_path, "fail");
    dir.watch(&t);
    until(&dir, &wakes, "down", |s| is_down(s, &t));

    let ticket = dir.spawn(&t, SpawnOptions::shell("f1", 80, 24));
    let err = done(&dir, &wakes, ticket).err().expect("the spawn fails");
    assert!(err.contains("exit status: 1"), "{err}");
    assert!(err.contains("(g3d-termd: the fake daemon broke)"), "{err}");
    assert!(!err.contains("second line"), "{err}");
    drop(dir);
    let _ = std::fs::remove_dir_all(&dir_path);
}

#[test]
fn two_directories_spawning_into_one_down_namespace_share_one_daemon() {
    let Some(scratch) = Scratch::new("race") else {
        return;
    };
    let t = scratch.target("race");
    let (a, a_wakes) = directory();
    let (b, b_wakes) = directory();
    let ta = a.spawn(&t, SpawnOptions::shell("a1", 80, 24));
    let tb = b.spawn(&t, SpawnOptions::shell("b1", 80, 24));
    done(&a, &a_wakes, ta).expect("a spawns");
    done(&b, &b_wakes, tb).expect("b spawns");
    let both = Some(vec!["a1".to_owned(), "b1".to_owned()]);
    until(&a, &a_wakes, "both listed in a", |s| ids(s, &t) == both);
    until(&b, &b_wakes, "both listed in b", |s| ids(s, &t) == both);
    assert_eq!(scratch.holder_pids().len(), 1, "one daemon");
}

#[test]
fn refresh_brings_a_new_title_and_a_closed_terminal_never_returns() {
    let Some(scratch) = Scratch::new("fresh") else {
        return;
    };
    let t = scratch.target("fresh");
    scratch.start("fresh");
    let (dir, wakes) = directory();
    dir.watch(&t);
    until(&dir, &wakes, "live", |s| ids(s, &t).is_some());

    // A detached terminal retitles itself when the test writes a line to its fifo.
    let fifo = scratch.dir.join("go");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo(3) on a NUL-terminated path in our private scratch directory.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let other = scratch.client("fresh");
    let script = format!(
        "printf '\\033]2;before\\007'; read x < '{}'; printf '\\033]2;after\\007'; exec cat",
        fifo.display()
    );
    create(&other, "w1", &["/bin/sh", "-c", &script]);
    until(&dir, &wakes, "w1 listed", |s| {
        ids(s, &t) == Some(vec!["w1".into()])
    });
    let watch = other
        .subscribe_with(&subscribe_raw("w1", Role::Watch))
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&fifo)
        .unwrap()
        .write_all(b"go\n")
        .unwrap();
    // termd records the title before it sends the event.
    loop {
        match other.events().recv().unwrap() {
            Event::Title { handle, title } if handle == watch.handle && title == "after" => break,
            _ => {}
        }
    }
    let title = |s: &Snapshot| match state(s, &t) {
        Some(NsState::Live(terms)) => terms.first().map(|x| x.title.clone()),
        _ => None,
    };
    assert_ne!(
        title(&dir.snapshot()).as_deref(),
        Some("after"),
        "follow has no titles"
    );
    dir.refresh();
    until(&dir, &wakes, "refreshed title", |s| {
        title(s).as_deref() == Some("after")
    });

    // Terminals closed while refreshes are in flight never come back: each round ends with a
    // created marker that follows the close on the wire.
    for round in 0..20 {
        let gone = format!("g{round}");
        let mark = format!("m{round}");
        create(&other, &gone, &["/bin/sh", "-c", "exec cat"]);
        until(&dir, &wakes, "gone listed", |s| {
            ids(s, &t).is_some_and(|v| v.contains(&gone))
        });
        dir.refresh();
        dir.refresh();
        other.kill(&gone).unwrap();
        dir.refresh();
        create(&other, &mark, &["/bin/sh", "-c", "exec cat"]);
        let snap = until(&dir, &wakes, "marker listed", |s| {
            ids(s, &t).is_some_and(|v| v.contains(&mark))
        });
        assert!(!ids(&snap, &t).unwrap().contains(&gone), "round {round}");
        other.kill(&mark).unwrap();
    }
    // A last refresh settles on termd's own list.
    dir.refresh();
    until(&dir, &wakes, "only w1", |s| {
        ids(s, &t) == Some(vec!["w1".into()])
    });
}

#[test]
fn dropping_the_directory_does_not_wait_for_a_stuck_dial() {
    let Some(scratch) = Scratch::new("stuck") else {
        return;
    };
    let t = scratch.target("stuck");
    // Accepts and never answers HELLO.
    let listener = UnixListener::bind(t.resolve_socket().unwrap()).unwrap();
    let (alive_tx, alive_rx) = mpsc::channel::<()>();
    let alive_tx = Mutex::new(alive_tx);
    let dir = TerminalDirectory::new(
        HubOptions::default(),
        Arc::new(move || {
            let _ = alive_tx.lock().unwrap().send(());
        }),
    );
    dir.watch(&t);
    let (stream, _) = listener.accept().unwrap();
    drop(dir);
    // The dial is still waiting on us: drop did not wait for its handshake to time out.
    stream.set_nonblocking(true).unwrap();
    loop {
        match (&stream).read(&mut [0u8; 64]) {
            Ok(n) if n > 0 => {} // its HELLO
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            other => panic!("the directory's dial should still be open after drop: {other:?}"),
        }
    }
    // Ending the dial ends the controller, and with it the last hold on `wake`.
    drop(stream);
    while alive_rx.recv().is_ok() {}
}

/// A stand-in `stream.sock`: answers `watch_links` with a host coming up on cue, refuses
/// `dial` with `host_offline` until either the first dial has happened (`gate_on_link == false`)
/// or the host link event has fired (`gate_on_link == true`), and splices later dials to a real
/// termd socket once it listens (`not_ready` before). With `hold`, a spliced dial whose termd
/// side ends stays open on the client's side until `hold` sends (or its sender drops).
fn fake_bus(
    listener: UnixListener,
    termd: PathBuf,
    links: Receiver<()>,
    linked: mpsc::Sender<()>,
    hold: Option<Receiver<()>>,
    gate_on_link: bool,
) {
    let links = Arc::new(Mutex::new(links));
    let link_up = Arc::new(AtomicBool::new(!gate_on_link));
    let hold = hold.map(|rx| Arc::new(Mutex::new(rx)));
    let mut dials = 0;
    for conn in listener.incoming() {
        let mut conn = conn.unwrap();
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while conn.read(&mut byte).unwrap_or(0) == 1 && byte[0] != b'\n' {
            line.push(byte[0]);
        }
        let line = String::from_utf8_lossy(&line).into_owned();
        if line.contains("watch_links") {
            let links = Arc::clone(&links);
            let link_up = Arc::clone(&link_up);
            let linked = linked.clone();
            thread::spawn(move || {
                conn.write_all(b"{\"ev\":\"bus\",\"up\":true}\n").unwrap();
                let _ = linked.send(());
                if links.lock().unwrap().recv().is_ok() {
                    link_up.store(true, Ordering::Release);
                    let _ = conn
                        .write_all(b"{\"ev\":\"link\",\"host\":\"peera\",\"up\":true,\"ver\":1}\n");
                }
                let _ = BufReader::new(conn).read_line(&mut String::new());
            });
        } else if line.contains("dial") {
            dials += 1;
            if (gate_on_link && !link_up.load(Ordering::Acquire)) || (!gate_on_link && dials == 1) {
                let _ = conn.write_all(
                    b"{\"ok\":false,\"code\":\"host_offline\",\"message\":\"peera is away\"}\n",
                );
                continue;
            }
            let Ok(upstream) = UnixStream::connect(&termd) else {
                let _ = conn.write_all(
                    b"{\"ok\":false,\"code\":\"not_ready\",\"message\":\"no termd yet\"}\n",
                );
                continue;
            };
            conn.write_all(b"{\"ok\":true}\n").unwrap();
            let (mut a, mut b) = (conn.try_clone().unwrap(), upstream.try_clone().unwrap());
            thread::spawn(move || {
                let _ = std::io::copy(&mut a, &mut b);
                let _ = b.shutdown(std::net::Shutdown::Both);
            });
            let (mut c, mut d) = (upstream, conn);
            let hold = hold.clone();
            thread::spawn(move || {
                let _ = std::io::copy(&mut c, &mut d);
                if let Some(hold) = hold {
                    let _ = hold.lock().unwrap().recv();
                }
                let _ = d.shutdown(std::net::Shutdown::Both);
            });
        } else {
            return; // the test's own stop connection
        }
    }
}

#[test]
fn a_remote_namespace_comes_up_when_its_host_link_does() {
    let Some(scratch) = Scratch::new("far") else {
        return;
    };
    scratch.start("far");
    let bus = scratch.dir.join("stream.sock");
    let termd_sock = scratch.target("far").resolve_socket().unwrap();
    let (links_tx, links_rx) = mpsc::channel();
    let (linked_tx, linked_rx) = mpsc::channel();
    let listener = UnixListener::bind(&bus).unwrap();
    let server = thread::spawn(move || {
        fake_bus(listener, termd_sock, links_rx, linked_tx, None, true);
    });

    let (dir, wakes) = directory();
    let upper = Target::bus_stream(&bus, "PeerA", "far");
    let lower = Target::bus_stream(&bus, "peera", "far");
    dir.watch(&upper);
    dir.watch(&lower);
    assert_eq!(
        dir.snapshot().namespaces.len(),
        1,
        "host names fold to one namespace"
    );
    linked_rx.recv().unwrap();
    until(&dir, &wakes, "remote down", |s| is_down(s, &lower));

    links_tx.send(()).unwrap();
    until(&dir, &wakes, "remote live", |s| ids(s, &lower).is_some());
    let ticket = dir.spawn(&upper, SpawnOptions::shell("r1", 80, 24));
    assert_eq!(done(&dir, &wakes, ticket).expect("remote spawn").id(), "r1");
    until(&dir, &wakes, "r1 listed", |s| {
        ids(s, &lower) == Some(vec!["r1".into()])
    });

    drop(dir);
    drop(links_tx);
    drop(UnixStream::connect(&bus).unwrap());
    server.join().unwrap();
}

#[test]
fn a_request_on_a_down_remote_namespace_dials_again() {
    // The host is linked but its termd is not up at the first dial; it starts later and no link
    // event says so. An attach then dials once more and finds it.
    let Some(scratch) = Scratch::new("redial") else {
        return;
    };
    let bus = scratch.dir.join("stream.sock");
    let termd_sock = scratch.target("redial").resolve_socket().unwrap();
    let (_links_tx, links_rx) = mpsc::channel();
    let (linked_tx, linked_rx) = mpsc::channel();
    let listener = UnixListener::bind(&bus).unwrap();
    let server = thread::spawn(move || {
        fake_bus(listener, termd_sock, links_rx, linked_tx, None, false);
    });

    let (dir, wakes) = directory();
    let t = Target::bus_stream(&bus, "peera", "redial");
    dir.watch(&t);
    linked_rx.recv().unwrap();
    until(&dir, &wakes, "remote down", |s| is_down(s, &t));
    let early = dir.attach(&t, "r0");
    // With the first dial's error still standing this would fail at once.
    scratch.start("redial");
    let other = scratch.client("redial");
    create(&other, "r0", &["/bin/sh", "-c", "exec cat"]);
    let late = dir.attach(&t, "r0");
    let first = done(&dir, &wakes, early);
    assert_eq!(
        done(&dir, &wakes, late).expect("redialed attach").id(),
        "r0"
    );
    // The early request either shared that attempt or had its own before termd came up.
    if let Ok(session) = first {
        assert_eq!(session.id(), "r0");
    }
    until(&dir, &wakes, "remote live", |s| ids(s, &t).is_some());

    drop(dir);
    drop(UnixStream::connect(&bus).unwrap());
    server.join().unwrap();
}

/// Waits until `t`, the only group behind the fake bus, is live. The bus refuses its first dial;
/// the bus coming up nudges it once more, which the bus splices. Nothing else nudges it, so
/// no nudge is left over for later.
fn remote_live(dir: &TerminalDirectory, wakes: &Receiver<()>, t: &Target) {
    until(dir, wakes, "remote live", |s| ids(s, t).is_some());
}

#[test]
fn a_remote_group_held_down_comes_back_when_its_host_serves_it_again() {
    // The host's link stays up throughout: only what it serves says the group is back.
    let Some(scratch) = Scratch::new("back") else {
        return;
    };
    scratch.start("back");
    let bus = scratch.dir.join("stream.sock");
    let termd_sock = scratch.target("back").resolve_socket().unwrap();
    let (_links_tx, links_rx) = mpsc::channel();
    let (linked_tx, linked_rx) = mpsc::channel();
    let listener = UnixListener::bind(&bus).unwrap();
    let server = thread::spawn(move || {
        fake_bus(listener, termd_sock, links_rx, linked_tx, None, false);
    });

    let (dir, wakes) = directory();
    let t = Target::bus_stream(&bus, "peera", "back");
    let served = ["back".to_owned()];
    dir.watch(&t);
    dir.set_remote_groups(&bus, "peera", &served);
    linked_rx.recv().unwrap();
    remote_live(&dir, &wakes, &t);

    let exit = Exit::of(scratch.holder_pids()[0]);
    scratch.client("back").stop().unwrap();
    until(&dir, &wakes, "down after stop", |s| is_down(s, &t));
    dir.set_remote_groups(&bus, "peera", &[]);
    exit.wait();
    scratch.start("back");
    dir.set_remote_groups(&bus, "peera", &served);
    until(&dir, &wakes, "live again", |s| ids(s, &t).is_some());

    drop(dir);
    drop(UnixStream::connect(&bus).unwrap());
    server.join().unwrap();
}

#[test]
fn a_remote_group_replaced_under_a_reconnect_goes_live_on_the_new_daemon() {
    // The old daemon dies and a new one listens before the directory's connection sees it go:
    // the reconnect reaches a different instance, and nothing else will say it is up.
    let Some(scratch) = Scratch::new("reset") else {
        return;
    };
    scratch.start("reset");
    let bus = scratch.dir.join("stream.sock");
    let termd_sock = scratch.target("reset").resolve_socket().unwrap();
    let (_links_tx, links_rx) = mpsc::channel();
    let (linked_tx, linked_rx) = mpsc::channel();
    let (hold_tx, hold_rx) = mpsc::channel();
    let listener = UnixListener::bind(&bus).unwrap();
    let server = thread::spawn(move || {
        fake_bus(
            listener,
            termd_sock,
            links_rx,
            linked_tx,
            Some(hold_rx),
            false,
        );
    });

    let (dir, wakes) = directory();
    let t = Target::bus_stream(&bus, "peera", "reset");
    dir.set_remote_groups(&bus, "peera", &["reset".into()]);
    linked_rx.recv().unwrap();
    remote_live(&dir, &wakes, &t);
    create(
        &scratch.client("reset"),
        "old",
        &["/bin/sh", "-c", "exec cat"],
    );
    until(&dir, &wakes, "old listed", |s| {
        ids(s, &t) == Some(vec!["old".into()])
    });

    // The holder and its brain both go at once, so neither says the namespace is leaving.
    let holder = scratch.holder_pids()[0];
    let pids: Vec<i32> = std::iter::once(holder).chain(children(holder)).collect();
    let exits: Vec<Exit> = pids.iter().map(|&pid| Exit::of(pid)).collect();
    for &pid in &pids {
        // SAFETY: kill(2) on the holder this test started and its children.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    exits.into_iter().for_each(Exit::wait);
    scratch.start("reset");
    hold_tx.send(()).unwrap();
    until(&dir, &wakes, "live on the new daemon", |s| {
        ids(s, &t) == Some(Vec::new())
    });

    drop(hold_tx);
    drop(dir);
    drop(UnixStream::connect(&bus).unwrap());
    server.join().unwrap();
}

#[test]
fn a_killed_holder_ends_the_namespace_and_its_sessions() {
    let Some(scratch) = Scratch::new("kill9") else {
        return;
    };
    let t = scratch.target("kill9");
    scratch.start("kill9");
    let (dir, wakes) = directory();
    let ticket = dir.spawn(&t, SpawnOptions::shell("k1", 80, 24));
    let mut session = done(&dir, &wakes, ticket).expect("spawn");
    until(&dir, &wakes, "k1 listed", |s| {
        ids(s, &t) == Some(vec!["k1".into()])
    });
    let holder = scratch.holder_pids()[0];
    let exit = Exit::of(holder);
    // SAFETY: kill(2) on the holder this test started.
    unsafe {
        libc::kill(holder, libc::SIGKILL);
    }
    until(&dir, &wakes, "down after kill -9", |s| is_down(s, &t));
    // The connection ended, not the terminal (termd never said `closed`): the app keeps the
    // window and waits; the session says why.
    loop {
        session.pump();
        if !session.conn_state().is_live() {
            break;
        }
        wakes.recv().expect("wake");
    }
    assert!(!session.is_closed());
    exit.wait();
    // termd comes back: the terminal is gone, and the new list says so.
    scratch.start("kill9");
    until(&dir, &wakes, "live and empty", |s| {
        ids(s, &t) == Some(Vec::new())
    });
}

#[test]
fn reattaching_a_terminal_just_detached_is_never_refused() {
    let Some(scratch) = Scratch::new("reattach") else {
        return;
    };
    let t = scratch.target("reattach");
    let (dir, wakes) = directory();
    let ticket = dir.spawn(&t, SpawnOptions::shell("a1", 80, 24));
    let mut session = done(&dir, &wakes, ticket).expect("spawn");
    // Hide then reopen at once. Input queued ahead of the drop's unsubscribe keeps it waiting
    // while the attach runs on its own thread.
    for round in 0..200 {
        for _ in 0..16 {
            session.input(b"\n").unwrap();
        }
        drop(session);
        let ticket = dir.attach(&t, "a1");
        session = done(&dir, &wakes, ticket).unwrap_or_else(|err| panic!("round {round}: {err}"));
    }
}

#[test]
fn capture_answers_through_take_captured_and_never_dials() {
    let Some(scratch) = Scratch::new("capture") else {
        return;
    };
    let t = scratch.target("capture");
    let (dir, wakes) = directory();
    let plain = |id: &str| Capture {
        id: id.into(),
        format: Some(CaptureFormat::Plain),
        history_rows: Some(24),
        unwrap: None,
    };
    let captured = |ticket: Ticket| loop {
        if let Some(c) = dir.take_captured().into_iter().find(|c| c.ticket == ticket) {
            return c.result;
        }
        wakes.recv().expect("directory gone waiting for a capture");
    };

    // Down: refused at once, and no daemon is started for it.
    dir.watch(&t);
    until(&dir, &wakes, "down", |s| is_down(s, &t));
    assert!(captured(dir.capture(&t, plain("c1"))).is_err());
    assert!(scratch.holder_pids().is_empty());

    scratch.start("capture");
    until(&dir, &wakes, "live", |s| ids(s, &t).is_some());
    let other = scratch.client("capture");
    let fifo = scratch.dir.join("go");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo(3) on a NUL-terminated path in our private scratch directory.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let script = format!(
        "read x < '{}'; printf 'marker-42\\033]2;printed\\007'; exec cat",
        fifo.display()
    );
    create(&other, "c1", &["/bin/sh", "-c", &script]);
    let watch = other
        .subscribe_with(&subscribe_raw("c1", Role::Watch))
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&fifo)
        .unwrap()
        .write_all(b"go\n")
        .unwrap();
    // The title follows the marker in the same output, so termd's screen holds the marker.
    loop {
        match other.events().recv().unwrap() {
            Event::Title { handle, title } if handle == watch.handle && title == "printed" => break,
            _ => {}
        }
    }
    let reply = captured(dir.capture(&t, plain("c1"))).expect("capture");
    assert!(reply.text.contains("marker-42"));
    assert!(captured(dir.capture(&t, plain("nope"))).is_err());
    assert!(
        dir.take_done().is_empty(),
        "captures never land in take_done"
    );
}

#[test]
fn local_groups_come_and_go_with_their_daemons_and_a_pinned_one_stays_down() {
    let Some(scratch) = Scratch::new("groups") else {
        return;
    };
    let (early, late, pinned) = (
        scratch.target("early"),
        scratch.target("late"),
        scratch.target("pinned"),
    );
    scratch.start("early");
    scratch.start("pinned");
    let (dir, wakes) = directory();
    dir.watch(&pinned);
    dir.watch_local_groups(Some(&scratch.dir));
    until(&dir, &wakes, "early and pinned live", |s| {
        ids(s, &early).is_some() && ids(s, &pinned).is_some()
    });

    // A daemon that starts while watched appears.
    scratch.start("late");
    until(&dir, &wakes, "late live", |s| ids(s, &late).is_some());

    // Stopping a group through the directory ends it, and it leaves the snapshot.
    dir.stop(&early).unwrap();
    until(&dir, &wakes, "early gone", |s| state(s, &early).is_none());

    // A group asked for by name stays, down, when its daemon ends by itself.
    scratch.client("pinned").stop().unwrap();
    until(&dir, &wakes, "pinned down", |s| is_down(s, &pinned));
    assert!(ids(&dir.snapshot(), &late).is_some());
}

#[test]
fn a_hosts_groups_follow_what_it_serves_and_go_with_its_link() {
    let Some(scratch) = Scratch::new("remote-groups") else {
        return;
    };
    let sock = scratch.dir.join("stream.sock");
    let (dir, wakes) = directory();
    let a = Target::bus_stream(&sock, "box", "agents");
    let b = Target::bus_stream(&sock, "box", "tests");
    dir.set_remote_groups(&sock, "Box", &["agents".into(), "tests".into()]);
    until(&dir, &wakes, "both listed", |s| {
        state(s, &a).is_some() && state(s, &b).is_some()
    });
    dir.set_remote_groups(&sock, "box", &["agents".into()]);
    until(&dir, &wakes, "tests gone", |s| state(s, &b).is_none());
    assert!(state(&dir.snapshot(), &a).is_some());
    // Link down: the host serves nothing.
    dir.set_remote_groups(&sock, "box", &[]);
    until(&dir, &wakes, "all gone", |s| s.namespaces.is_empty());

    // A group someone holds a terminal of stays, down, when its host goes; the other leaves.
    dir.set_remote_groups(&sock, "box", &["agents".into(), "tests".into()]);
    dir.attach(&a, "t1");
    dir.set_remote_groups(&sock, "box", &[]);
    until(&dir, &wakes, "agents down, tests gone", |s| {
        is_down(s, &a) && state(s, &b).is_none()
    });
}

#[test]
fn killing_an_id_kills_it_only_in_its_own_group() {
    let Some(scratch) = Scratch::new("same-id") else {
        return;
    };
    let (a, b) = (scratch.target("ga"), scratch.target("gb"));
    scratch.start("ga");
    scratch.start("gb");
    create(&scratch.client("ga"), "t1", &["/bin/sh", "-c", "exec cat"]);
    create(&scratch.client("gb"), "t1", &["/bin/sh", "-c", "exec cat"]);
    let (dir, wakes) = directory();
    dir.watch(&a);
    dir.watch(&b);
    until(&dir, &wakes, "both list t1", |s| {
        ids(s, &a) == Some(vec!["t1".into()]) && ids(s, &b) == Some(vec!["t1".into()])
    });
    dir.kill(&b, "t1").unwrap();
    until(&dir, &wakes, "t1 gone from gb", |s| {
        ids(s, &b) == Some(Vec::new())
    });
    assert_eq!(ids(&dir.snapshot(), &a), Some(vec!["t1".into()]));
}

#[test]
fn set_label_updates_live_directory_snapshot_and_clears() {
    use term_session::WelcomeExt;
    let Some(scratch) = Scratch::new("label") else {
        return;
    };
    let target = scratch.target("lbl");
    scratch.start("lbl");
    let client = scratch.client("lbl");
    if !client.welcome().has_feature("label") {
        return;
    }
    create(&client, "t1", &["/bin/sh", "-c", "exec cat"]);
    let (dir, wakes) = directory();
    dir.watch(&target);
    until(&dir, &wakes, "t1 listed", |s| {
        ids(s, &target) == Some(vec!["t1".into()])
    });

    let ticket = dir.set_label(&target, "t1", "builder · main").unwrap();
    let acked = Mutex::new(Vec::new());
    until(&dir, &wakes, "label pushed to snapshot and acked", |s| {
        let mut a = acked.lock().unwrap();
        a.extend(dir.take_acked());
        matches!(
            s.namespaces.get(&target),
            Some(NsState::Live(terms)) if terms.iter().any(|t| t.id == "t1" && t.label == "builder · main")
        ) && a.iter().any(|r| r.ticket == ticket && r.result.is_ok())
    });

    dir.set_label(&target, "t1", "").unwrap();
    until(&dir, &wakes, "label cleared in snapshot", |s| {
        matches!(
            s.namespaces.get(&target),
            Some(NsState::Live(terms)) if terms.iter().any(|t| t.id == "t1" && t.label.is_empty())
        )
    });
}
