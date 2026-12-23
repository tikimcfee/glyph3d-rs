//! Integration contract tests exercising `local-sock`'s re-exported `rmux-ipc` surface
//! (`server`, `dir`, `creds`, `pipe`, `fd_pass`, `fs_watch`), keeping glyph3d-rs's socket,
//! directory, EMFILE-survival, `SCM_RIGHTS`, and OS file-watch invariants directly covered
//! in-workspace across both Linux and macOS.

#![cfg(unix)]

use std::collections::VecDeque;
use std::ffi::CString;
use std::fs;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::net::Shutdown;
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use local_sock::sync::Locked;
use local_sock::{
    check_socket_dir, check_socket_parent, current_euid, ensure_private_dir, ensure_socket_dir,
    ensure_socket_parent, ensure_trusted_output_parent, lock_file_path, peer_uid, read_bounded,
    recv_split_pair, recv_with_fds, run_accept_loop, send_split_pair, send_with_fds,
    verify_existing_private_dir, verify_peer_uid, write_atomic, AcceptConfig, AcceptHandler,
    AcceptLoopHandle, BindError, BindOptions, BoundSocket, ClientSlotGuard, PathWatcher, SelfPipe,
    SocketLock, SocketWatcher, WatchEvent, MAX_PASS_FDS,
};

/// Serializes child-spawning tests (which inherit open FDs until `exec`) against tests whose
/// assertions rely on no foreign process holding a lock/socket descriptor.
static DESCRIPTORS: Mutex<()> = Mutex::new(());
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Short `/tmp/lsock-...` scratch directory guaranteed well under macOS `SUN_LEN` (104 bytes).
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(format!(
            "/tmp/ls-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// server (`BoundSocket`, `SocketLock`, `run_accept_loop`, EMFILE survival)
// ---------------------------------------------------------------------------

#[test]
fn bound_socket_rejects_regular_file_symlink_and_active_listener_and_guards_dev_ino() {
    let _descriptors = DESCRIPTORS.locked();
    let scratch = Scratch::new("bind");
    let reg = scratch.0.join("reg.sock");
    fs::write(&reg, b"keep").expect("write reg");
    assert!(matches!(
        BoundSocket::bind_private(&reg, BindOptions::default()),
        Err(BindError::NotASocket(_))
    ));
    assert_eq!(fs::read(&reg).unwrap(), b"keep");
    assert!(
        !lock_file_path(&reg).exists(),
        "must not create lock beside non-socket"
    );

    let sock = scratch.0.join("live.sock");
    let bound = BoundSocket::bind_private(&sock, BindOptions::default()).expect("bind live");
    assert_eq!(
        fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(matches!(
        BoundSocket::bind_private(&sock, BindOptions::default()),
        Err(BindError::AlreadyRunning { .. })
    ));
    drop(bound);
    assert!(!sock.exists(), "Drop must unlink owned socket");

    // Stale socket without a holder is taken over cleanly.
    let stale = UnixListener::bind(&sock).expect("bind stale");
    drop(stale);
    assert!(sock.exists());
    let bound2 = BoundSocket::bind_private(&sock, BindOptions::default()).expect("take stale");
    let original_ino = bound2.dev_ino();
    // If another file replaces the path externally, Drop must NOT unlink the replacement.
    fs::remove_file(&sock).expect("remove");
    let replacement = UnixListener::bind(&sock).expect("bind replacement");
    let rep_meta = fs::symlink_metadata(&sock).expect("stat replacement");
    assert_ne!((rep_meta.dev(), rep_meta.ino()), original_ino);
    drop(bound2);
    assert!(sock.exists(), "Drop must not unlink a different inode");
    drop(replacement);
}

#[test]
fn accept_loop_enforces_uid_max_clients_and_clean_shutdown() {
    let scratch = Scratch::new("acc");
    let sock = scratch.0.join("s.sock");
    let mut bound = BoundSocket::bind_private(&sock, BindOptions::default()).expect("bind");
    let listener = bound.take_listener().expect("listener");
    let (handle, state) = AcceptLoopHandle::pair().expect("pair");
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (overflow_tx, overflow_rx) = mpsc::channel();

    struct TestHandler {
        accepted_tx: mpsc::Sender<(UnixStream, ClientSlotGuard)>,
        overflow_tx: mpsc::Sender<()>,
    }
    impl AcceptHandler for TestHandler {
        fn on_accept(&mut self, mut s: UnixStream, slot: ClientSlotGuard) {
            let _ = s.write_all(b"OK");
            let _ = self.accepted_tx.send((s, slot));
        }
        fn on_overflow(&mut self, mut s: UnixStream) {
            let _ = s.write_all(b"FULL");
            let _ = s.shutdown(Shutdown::Both);
            let _ = self.overflow_tx.send(());
        }
    }

    let thread = thread::spawn(move || {
        let mut h = TestHandler {
            accepted_tx,
            overflow_tx,
        };
        run_accept_loop(
            listener,
            state,
            AcceptConfig {
                expected_uid: current_euid(),
                max_clients: Some(1),
                nonblocking_streams: false,
            },
            &mut h,
        );
    });

    let mut c1 = UnixStream::connect(&sock).expect("connect c1");
    let mut buf = [0u8; 2];
    c1.read_exact(&mut buf).expect("read OK");
    assert_eq!(&buf, b"OK");
    let (srv_c1, slot1) = accepted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive slot1");
    assert_eq!(handle.active_clients(), 1);

    // Second concurrent client hits max_clients=1 overflow path.
    let mut c2 = UnixStream::connect(&sock).expect("connect c2");
    let mut ov = [0u8; 4];
    c2.read_exact(&mut ov).expect("read FULL");
    assert_eq!(&ov, b"FULL");
    overflow_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("overflow event");

    drop(srv_c1);
    drop(slot1);
    drop(c1);

    // Third client succeeds once slot1 is freed.
    let mut c3 = UnixStream::connect(&sock).expect("connect c3");
    c3.read_exact(&mut buf).expect("read OK after release");
    assert_eq!(&buf, b"OK");
    let (_srv_c3, _slot3) = accepted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive slot3");

    handle.signal_shutdown();
    thread.join().expect("join accept thread");
    assert!(!handle.is_alive());
}

#[test]
fn a_handler_that_makes_room_has_the_waiting_peer_take_the_freed_slot() {
    let scratch = Scratch::new("room");
    let sock = scratch.0.join("s.sock");
    let mut bound = BoundSocket::bind_private(&sock, BindOptions::default()).expect("bind");
    let listener = bound.take_listener().expect("listener");
    let (handle, state) = AcceptLoopHandle::pair().expect("pair");
    let (overflow_tx, overflow_rx) = mpsc::channel();

    struct Evicting {
        held: VecDeque<(UnixStream, ClientSlotGuard)>,
        accepted: u8,
        make_room: Arc<AtomicBool>,
        overflow_tx: mpsc::Sender<()>,
    }
    impl AcceptHandler for Evicting {
        fn on_accept(&mut self, mut s: UnixStream, slot: ClientSlotGuard) {
            self.accepted += 1;
            let _ = s.write_all(&[b'0' + self.accepted]);
            self.held.push_back((s, slot));
        }
        fn make_room(&mut self) -> bool {
            if !self.make_room.load(Ordering::Acquire) {
                return false;
            }
            match self.held.pop_front() {
                Some((s, slot)) => {
                    let _ = s.shutdown(Shutdown::Both);
                    drop(slot);
                    true
                }
                None => false,
            }
        }
        fn on_overflow(&mut self, mut s: UnixStream) {
            let _ = s.write_all(b"F");
            let _ = s.shutdown(Shutdown::Both);
            let _ = self.overflow_tx.send(());
        }
    }

    let make_room = Arc::new(AtomicBool::new(true));
    let switch = Arc::clone(&make_room);
    let thread = thread::spawn(move || {
        let mut h = Evicting {
            held: VecDeque::new(),
            accepted: 0,
            make_room: switch,
            overflow_tx,
        };
        run_accept_loop(
            listener,
            state,
            AcceptConfig {
                expected_uid: current_euid(),
                max_clients: Some(2),
                nonblocking_streams: false,
            },
            &mut h,
        );
    });
    let connect = || {
        let mut c = UnixStream::connect(&sock).expect("connect");
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut greeting = [0u8; 1];
        c.read_exact(&mut greeting).expect("a greeting");
        (c, greeting[0])
    };

    let (mut c1, g1) = connect();
    let (_c2, g2) = connect();
    assert_eq!((g1, g2), (b'1', b'2'));
    // Both slots are taken: the third is let in, and the first is the one that ends.
    let (_c3, g3) = connect();
    assert_eq!(
        g3, b'3',
        "the waiting peer was refused although room was made"
    );
    let mut rest = [0u8; 1];
    assert_eq!(c1.read(&mut rest).expect("end of stream"), 0);
    assert_eq!(
        handle.active_clients(),
        2,
        "the freed slot was not the one taken"
    );
    assert!(overflow_rx.try_recv().is_err());

    // A handler that makes no room: the peer overflows, as before.
    make_room.store(false, Ordering::Release);
    let (_c4, g4) = connect();
    assert_eq!(g4, b'F');
    overflow_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("overflow event");
    assert_eq!(handle.active_clients(), 2);

    handle.signal_shutdown();
    thread.join().expect("join accept thread");
}

#[test]
fn socket_lock_rejects_directory_and_fifo_without_blocking() {
    let scratch = Scratch::new("lock");

    // A directory at `<sock>.lock` must be rejected.
    let sock_dir = scratch.0.join("dir.sock");
    fs::create_dir(lock_file_path(&sock_dir)).expect("mkdir lock");
    let err = SocketLock::acquire(&sock_dir).expect_err("dir lock must fail");
    assert!(matches!(err, BindError::Lock { .. }), "got {err:?}");

    // FIFO at `<sock>.lock` must be rejected immediately without blocking on O_RDONLY.
    let sock_fifo = scratch.0.join("fifo.sock");
    let fifo_path = lock_file_path(&sock_fifo);
    let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("cstring");
    // SAFETY: `c_fifo` is a valid NUL-terminated path for `mkfifo(3)`.
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());
    let err = SocketLock::acquire(&sock_fifo).expect_err("fifo lock must fail");
    assert!(matches!(err, BindError::Lock { .. }), "got {err:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn accept_loop_survives_emfile_without_exiting_or_spinning() {
    const CHILD_ENV: &str = "LOCAL_SOCK_EMFILE_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        run_emfile_child();
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let child = {
        let _spawning = DESCRIPTORS.locked();
        std::process::Command::new(exe)
            .env(CHILD_ENV, "1")
            .arg("--exact")
            .arg("accept_loop_survives_emfile_without_exiting_or_spinning")
            .arg("--nocapture")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn EMFILE child")
    };
    let output = child.wait_with_output().expect("EMFILE child's output");
    assert!(
        output.status.success(),
        "EMFILE child failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
fn run_emfile_child() {
    const WAIT: Duration = Duration::from_secs(60);
    let scratch = Scratch::new("emf");
    let sock = scratch.0.join("e.sock");
    let mut bound = BoundSocket::bind_private(&sock, BindOptions::default()).expect("bind");
    let listener = bound.take_listener().expect("listener");
    let (handle, state) = AcceptLoopHandle::pair().expect("pair");
    let (warn_tx, warn_rx) = mpsc::channel::<String>();
    let (ok_tx, ok_rx) = mpsc::channel::<()>();

    struct EmfileHandler {
        ok_tx: mpsc::Sender<()>,
        warn_tx: mpsc::Sender<String>,
    }
    impl AcceptHandler for EmfileHandler {
        fn on_accept(&mut self, mut s: UnixStream, slot: ClientSlotGuard) {
            let _ = s.write_all(b"HI");
            drop(s);
            drop(slot);
            let _ = self.ok_tx.send(());
        }
        fn on_warn(&mut self, msg: &str) {
            let _ = self.warn_tx.send(msg.to_owned());
        }
    }

    let thread = thread::spawn(move || {
        let mut h = EmfileHandler { ok_tx, warn_tx };
        run_accept_loop(
            listener,
            state,
            AcceptConfig {
                expected_uid: current_euid(),
                max_clients: Some(8),
                nonblocking_streams: false,
            },
            &mut h,
        );
    });

    // Warm up once BEFORE lowering RLIMIT_NOFILE so `/dev/null` reserve fd is open and armed.
    {
        let mut warmup = UnixStream::connect(&sock).expect("warmup connect");
        warmup.set_read_timeout(Some(WAIT)).expect("warmup timeout");
        let mut buf = [0u8; 2];
        warmup.read_exact(&mut buf).expect("warmup HI");
        assert_eq!(&buf, b"HI");
        ok_rx.recv_timeout(WAIT).expect("warmup accepted");
    }

    let mut rlim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `&mut rlim` is valid writable storage for `getrlimit`.
    let get_rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
    assert_eq!(get_rc, 0);
    let new_rlim = libc::rlimit {
        rlim_cur: 64u64.min(rlim.rlim_max),
        rlim_max: rlim.rlim_max,
    };
    // SAFETY: `&new_rlim` is valid readable storage for `setrlimit`.
    let set_rc = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &new_rlim) };
    assert_eq!(set_rc, 0);

    let mut fillers: Vec<fs::File> = Vec::new();
    while let Ok(f) = fs::File::open("/dev/null") {
        fillers.push(f);
    }
    assert!(!fillers.is_empty(), "expected to fill descriptor table");

    // Free 1 fd for client connect while server `accept(2)` hits real kernel EMFILE.
    drop(fillers.pop());
    let mut probe = UnixStream::connect(&sock).expect("client connect under EMFILE");
    probe.set_read_timeout(Some(WAIT)).expect("probe timeout");

    let warn = warn_rx
        .recv_timeout(WAIT)
        .expect("accept loop must report EMFILE exhaustion");
    assert!(
        warn.contains("exhaustion"),
        "unexpected warning message: {warn:?}"
    );
    assert!(
        handle.is_alive(),
        "accept loop must stay alive after EMFILE"
    );

    let mut eof_buf = [0u8; 4];
    assert_eq!(
        probe.read(&mut eof_buf).expect("probe EOF read"),
        0,
        "reserve fd must shut down queued EMFILE client cleanly"
    );

    drop(probe);
    fillers.clear();
    handle.rearm_if_paused();

    let mut recovered = UnixStream::connect(&sock).expect("connect after FD recovery");
    recovered
        .set_read_timeout(Some(WAIT))
        .expect("recovered timeout");
    let mut buf = [0u8; 2];
    recovered
        .read_exact(&mut buf)
        .expect("read HI after EMFILE recovery");
    assert_eq!(&buf, b"HI");
    ok_rx
        .recv_timeout(WAIT)
        .expect("accepted callback after recovery");

    handle.signal_shutdown();
    thread.join().expect("join accept thread");
    assert!(!handle.is_alive());
}

// ---------------------------------------------------------------------------
// dir (`check_socket_dir`, `socket_parent`, `private_dir`, `output_parent`, `write_atomic`, `read_bounded`)
// ---------------------------------------------------------------------------

#[test]
fn check_socket_dir_rejects_missing_symlink_permissive_and_wrong_uid() {
    let scratch = Scratch::new("sdir");
    let uid = current_euid();

    let missing = scratch.0.join("absent");
    assert_eq!(
        check_socket_dir(&missing, uid).expect_err("missing").kind(),
        ErrorKind::NotFound
    );

    let good = scratch.0.join("good");
    ensure_socket_dir(&good, uid).expect("ensure good");
    check_socket_dir(&good, uid).expect("check good");
    assert_eq!(
        fs::symlink_metadata(&good).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let wrong_uid = if uid == u32::MAX { 0 } else { uid + 1 };
    assert_eq!(
        check_socket_dir(&good, wrong_uid)
            .expect_err("wrong uid")
            .kind(),
        ErrorKind::PermissionDenied
    );

    let link = scratch.0.join("link");
    symlink(&good, &link).expect("symlink");
    assert_eq!(
        check_socket_dir(&link, uid).expect_err("symlink").kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        ensure_socket_dir(&link, uid)
            .expect_err("ensure symlink")
            .kind(),
        ErrorKind::PermissionDenied
    );

    let loose = scratch.0.join("loose");
    fs::create_dir(&loose).expect("mkdir loose");
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o750)).expect("chmod 0750");
    assert_eq!(
        check_socket_dir(&loose, uid).expect_err("0750").kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        ensure_socket_dir(&loose, uid)
            .expect_err("ensure must refuse 0750")
            .kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        fs::symlink_metadata(&loose).unwrap().permissions().mode() & 0o777,
        0o750
    );
}

#[test]
fn socket_parent_rejects_root_empty_parent_dir_and_bare_relative_in_unsafe_cwd() {
    let uid = current_euid();
    assert_eq!(
        check_socket_parent(Path::new(""), uid)
            .expect_err("empty")
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        check_socket_parent(Path::new("/"), uid)
            .expect_err("root")
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        ensure_socket_parent(Path::new("/tmp/a/../b/ctrl.sock"), uid)
            .expect_err("parent traversal")
            .kind(),
        ErrorKind::InvalidInput
    );
    let cwd = std::env::current_dir().expect("cwd");
    let cwd_perm = fs::symlink_metadata(&cwd).unwrap().permissions().mode() & 0o077;
    if cwd_perm != 0 {
        assert_eq!(
            check_socket_parent(Path::new("bare.sock"), uid)
                .expect_err("bare relative in non-0700 CWD must fail")
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            ensure_socket_parent(Path::new("bare.sock"), uid)
                .expect_err("ensure bare relative in non-0700 CWD must fail")
                .kind(),
            ErrorKind::PermissionDenied
        );
    }
}

#[test]
fn private_dir_rejects_root_dot_writable_ancestors_and_writable_symlink_target_ancestors() {
    let scratch = Scratch::new("pdir");
    let uid = current_euid();

    if uid != 0 {
        assert!(verify_existing_private_dir(Path::new("/"), "test").is_err());
        assert!(ensure_private_dir(Path::new("/"), "test").is_err());
        assert!(verify_existing_private_dir(Path::new("/tmp"), "test").is_err());
        assert!(ensure_private_dir(Path::new("/tmp"), "test").is_err());
    }

    assert!(verify_existing_private_dir(&scratch.0.join("a/../b"), "test").is_err());

    let real_parent = scratch.0.join("real-parent");
    fs::create_dir(&real_parent).expect("mkdir real_parent");
    fs::set_permissions(&real_parent, fs::Permissions::from_mode(0o700)).expect("chmod");
    let link_parent = scratch.0.join("link-parent");
    symlink(&real_parent, &link_parent).expect("symlink ancestor");
    let nested = link_parent.join("leaf");
    ensure_private_dir(&nested, "test dir").expect("euid ancestor symlink allowed");
    verify_existing_private_dir(&nested, "test dir").expect("verify existing");

    let leaf_link = scratch.0.join("leaf-link");
    symlink(&nested, &leaf_link).expect("symlink leaf");
    assert!(verify_existing_private_dir(&leaf_link, "test dir").is_err());

    let gw = scratch.0.join("group-writable");
    fs::create_dir(&gw).expect("mkdir gw");
    fs::set_permissions(&gw, fs::Permissions::from_mode(0o770)).expect("chmod 0770");
    assert!(verify_existing_private_dir(&gw, "test dir").is_err());

    let upg_ancestor = scratch.0.join("upg-ancestor");
    fs::create_dir(&upg_ancestor).expect("mkdir upg_ancestor");
    fs::set_permissions(&upg_ancestor, fs::Permissions::from_mode(0o775)).expect("chmod 0775");
    let priv_under_upg = upg_ancestor.join("state0700");
    ensure_private_dir(&priv_under_upg, "state")
        .expect("private dir under 0775 euid ancestor must succeed");
    verify_existing_private_dir(&priv_under_upg, "state")
        .expect("verify private dir under 0775 euid ancestor must succeed");
    assert_eq!(
        check_socket_dir(&priv_under_upg, uid)
            .expect_err("0775 ancestor must still fail strict check_socket_dir")
            .kind(),
        ErrorKind::PermissionDenied
    );

    let gw_child = gw.join("child0700");
    fs::create_dir(&gw_child).expect("mkdir child");
    fs::set_permissions(&gw_child, fs::Permissions::from_mode(0o700)).expect("chmod child");
    let symlink_into_gw = scratch.0.join("link-into-gw");
    symlink(&gw_child, &symlink_into_gw).expect("symlink into gw");
    let sock_under_bad_link = symlink_into_gw.join("sockdir");
    fs::create_dir(&sock_under_bad_link).expect("mkdir sockdir");
    fs::set_permissions(&sock_under_bad_link, fs::Permissions::from_mode(0o700))
        .expect("chmod sockdir");
    assert_eq!(
        check_socket_dir(&sock_under_bad_link, uid)
            .expect_err("symlink into 0770 parent must fail check_socket_dir")
            .kind(),
        ErrorKind::PermissionDenied
    );

    let ww_ancestor = scratch.0.join("ww-ancestor");
    fs::create_dir(&ww_ancestor).expect("mkdir ww_ancestor");
    fs::set_permissions(&ww_ancestor, fs::Permissions::from_mode(0o777)).expect("chmod 0777");
    let ww_child = ww_ancestor.join("child0700");
    fs::create_dir(&ww_child).expect("mkdir ww_child");
    fs::set_permissions(&ww_child, fs::Permissions::from_mode(0o700)).expect("chmod ww_child");
    assert!(verify_existing_private_dir(&ww_child, "test dir").is_err());
    assert!(ensure_private_dir(&ww_child.join("leaf"), "test dir").is_err());
    assert!(ensure_trusted_output_parent(&ww_child, "capture").is_err());
    assert_eq!(
        check_socket_dir(&ww_child, uid)
            .expect_err("0777 ancestor must fail check_socket_dir")
            .kind(),
        ErrorKind::PermissionDenied
    );
    let symlink_into_ww = scratch.0.join("link-into-ww");
    symlink(&ww_child, &symlink_into_ww).expect("symlink into ww");
    assert!(ensure_private_dir(&symlink_into_ww.join("leaf"), "test dir").is_err());
    assert!(ensure_trusted_output_parent(&symlink_into_ww.join("out"), "capture").is_err());
}

#[test]
fn trusted_output_parent_allows_tmp_and_0775_user_dir_but_rejects_world_writable_or_symlink() {
    let scratch = Scratch::new("outp");

    ensure_trusted_output_parent(&std::env::temp_dir(), "capture")
        .expect("/tmp must be allowed as trusted output parent");

    let upg = scratch.0.join("upg");
    fs::create_dir(&upg).expect("mkdir upg");
    fs::set_permissions(&upg, fs::Permissions::from_mode(0o775)).expect("chmod 0775");
    ensure_trusted_output_parent(&upg, "capture")
        .expect("0775 euid-owned dir must be allowed as trusted output parent");
    let upg_nested = upg.join("out");
    fs::create_dir(&upg_nested).expect("mkdir upg/out");
    fs::set_permissions(&upg_nested, fs::Permissions::from_mode(0o775)).expect("chmod 0775");
    ensure_trusted_output_parent(&upg_nested, "capture")
        .expect("0775 child under 0775 euid ancestor must be allowed as trusted output parent");

    let ww = scratch.0.join("ww");
    fs::create_dir(&ww).expect("mkdir ww");
    fs::set_permissions(&ww, fs::Permissions::from_mode(0o777)).expect("chmod 0777");
    assert!(ensure_trusted_output_parent(&ww, "capture").is_err());

    let link = scratch.0.join("out-link");
    symlink(&upg, &link).expect("symlink");
    assert!(ensure_trusted_output_parent(&link, "capture").is_err());
}

#[test]
fn write_atomic_replaces_private_file_and_refuses_symlink_or_dir() {
    let scratch = Scratch::new("atom");
    let path = scratch.0.join("state.json");

    write_atomic(&path, b"one").expect("first write");
    write_atomic(&path, b"two").expect("second write replaces");
    assert_eq!(fs::read(&path).unwrap(), b"two");
    assert_eq!(
        fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let names: Vec<_> = fs::read_dir(&scratch.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("state.json")]);

    let target = scratch.0.join("dotfiles-config.json");
    fs::write(&target, b"keep").unwrap();
    let link = scratch.0.join("config.json");
    symlink(&target, &link).unwrap();
    let err = write_atomic(&link, b"new").expect_err("symlink leaf refused");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&target).unwrap(), b"keep");

    let dir_leaf = scratch.0.join("dir-leaf");
    fs::create_dir(&dir_leaf).unwrap();
    assert_eq!(
        write_atomic(&dir_leaf, b"x").expect_err("dir leaf").kind(),
        ErrorKind::InvalidInput
    );

    let missing_parent = scratch.0.join("absent").join("f.json");
    assert!(write_atomic(&missing_parent, b"x").is_err());
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 4);
}

#[test]
fn read_bounded_reads_regular_files_and_refuses_fifo_and_oversize() {
    let scratch = Scratch::new("bnd");
    let file = scratch.0.join("f");
    fs::write(&file, b"12345678").unwrap();
    assert_eq!(read_bounded(&file, 8).unwrap(), b"12345678");
    assert_eq!(
        read_bounded(&file, 7).expect_err("oversize").kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(
        read_bounded(&scratch.0.join("absent"), 8)
            .expect_err("missing")
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        read_bounded(&scratch.0, 8).expect_err("dir").kind(),
        ErrorKind::InvalidInput
    );

    let fifo = scratch.0.join("fifo");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_fifo` is a valid NUL-terminated path for `mkfifo(3)`.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    assert_eq!(
        read_bounded(&fifo, 8).expect_err("fifo").kind(),
        ErrorKind::InvalidInput
    );

    let link = scratch.0.join("link");
    symlink(&file, &link).unwrap();
    assert_eq!(read_bounded(&link, 8).unwrap(), b"12345678");
}

// ---------------------------------------------------------------------------
// creds, pipe, fd_pass (`SCM_RIGHTS`)
// ---------------------------------------------------------------------------

#[test]
fn peer_uid_matches_current_euid_on_socketpair() {
    let (a, _b) = UnixStream::pair().expect("socketpair");
    let euid = current_euid();
    assert_eq!(peer_uid(&a).expect("peer_uid"), euid);
    assert!(verify_peer_uid(&a, euid).is_ok());

    let foreign = if euid == u32::MAX { 0 } else { euid + 1 };
    let err = verify_peer_uid(&a, foreign).expect_err("foreign uid must fail");
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
}

#[test]
fn self_pipe_signal_makes_read_end_pollable_and_drain_clears_it() {
    let pipe = SelfPipe::new().expect("SelfPipe::new");
    pipe.signal();
    let mut pfd = libc::pollfd {
        fd: pipe.read_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` references `pipe`'s live read fd.
    assert_eq!(unsafe { libc::poll(&raw mut pfd, 1, 0) }, 1);
    assert_ne!(pfd.revents & libc::POLLIN, 0);

    pipe.drain();
    pfd.revents = 0;
    // SAFETY: `pfd` references `pipe`'s live read fd.
    assert_eq!(unsafe { libc::poll(&raw mut pfd, 1, 0) }, 0);
}

#[test]
fn scm_rights_split_ctrl_and_data_fd_roundtrip() {
    let (server_sock, client_sock) = UnixStream::pair().expect("control pair");
    let (mut ctrl_peer, ctrl_send) = UnixStream::pair().expect("ctrl pair");
    let (mut data_peer, data_send) = UnixStream::pair().expect("data pair");

    let reply = br#"{"ok":true,"mode":"latest_wins","paired_control":true}"#;
    let sent = send_split_pair(&server_sock, reply, &ctrl_send, &data_send).expect("send pair");
    assert_eq!(sent, reply.len());
    drop(ctrl_send);
    drop(data_send);

    let mut buf = [0u8; 256];
    let (n, mut ctrl_recv, mut data_recv) =
        recv_split_pair(&client_sock, &mut buf).expect("recv pair");
    assert_eq!(&buf[..n], reply);

    for fd in [ctrl_recv.as_raw_fd(), data_recv.as_raw_fd()] {
        // SAFETY: querying flags on a valid owned socket descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags >= 0, "F_GETFD failed");
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "received fd must be CLOEXEC");
    }

    ctrl_peer.write_all(b"CTRL_HELLO").expect("write ctrl");
    data_peer.write_all(b"DATA_FRAME").expect("write data");

    let mut cbuf = [0u8; 10];
    let mut dbuf = [0u8; 10];
    ctrl_recv.read_exact(&mut cbuf).expect("read ctrl");
    data_recv.read_exact(&mut dbuf).expect("read data");
    assert_eq!(&cbuf, b"CTRL_HELLO");
    assert_eq!(&dbuf, b"DATA_FRAME");

    ctrl_recv.write_all(b"PLI_ACK").expect("reply ctrl");
    let mut ack = [0u8; 7];
    ctrl_peer.read_exact(&mut ack).expect("read ack");
    assert_eq!(&ack, b"PLI_ACK");
}

#[test]
fn scm_rights_rejects_empty_payload_with_fds_and_excess_fds() {
    let (a, b) = UnixStream::pair().expect("pair");
    let (x, _y) = UnixStream::pair().expect("fd");
    let err = send_with_fds(&a, &[], &[x.as_fd()]).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    let too_many = vec![x.as_fd(); MAX_PASS_FDS + 1];
    let err = send_with_fds(&a, b"x", &too_many).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    let mut buf = [0u8; 8];
    let err = recv_with_fds(&b, &mut buf, MAX_PASS_FDS + 1).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    let err = recv_with_fds(&b, &mut [], 1).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

#[test]
fn scm_rights_zero_fds_roundtrips_payload_cleanly() {
    let (a, b) = UnixStream::pair().expect("pair");
    let sent = send_with_fds(&a, b"plain-bytes", &[]).expect("send");
    assert_eq!(sent, 11);
    let mut buf = [0u8; 32];
    let (n, fds) = recv_with_fds(&b, &mut buf, 2).expect("recv");
    assert_eq!(&buf[..n], b"plain-bytes");
    assert!(fds.is_empty());
}

#[test]
fn scm_rights_msg_ctrunc_rejects_and_closes_excess_fds() {
    let (a, b) = UnixStream::pair().expect("pair");
    let (x1, mut y1) = UnixStream::pair().expect("fd1");
    let (x2, mut y2) = UnixStream::pair().expect("fd2");
    let (x3, mut y3) = UnixStream::pair().expect("fd3");

    let sent = send_with_fds(&a, b"ok", &[x1.as_fd(), x2.as_fd(), x3.as_fd()]).expect("send 3 fds");
    assert_eq!(sent, 2);
    // Drop sender copies so peer halves hit EOF iff `recv_with_fds` closes all received FDs.
    drop((x1, x2, x3));

    let mut buf = [0u8; 16];
    let err = recv_with_fds(&b, &mut buf, 1).expect_err("3 fds into max_fds=1 must fail");
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("MSG_CTRUNC") || err.to_string().contains("exceeding max_fds"),
        "{err}"
    );
    let mut eof = [0u8; 1];
    for (i, peer) in [&mut y1, &mut y2, &mut y3].into_iter().enumerate() {
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        assert_eq!(
            peer.read(&mut eof).expect("read peer"),
            0,
            "excess fd #{i} must be closed on rejection (no FD leak)"
        );
    }

    let (x4, mut y4) = UnixStream::pair().expect("fd4");
    let (x5, mut y5) = UnixStream::pair().expect("fd5");
    assert_eq!(
        send_with_fds(&a, b"no", &[x4.as_fd(), x5.as_fd()]).expect("send 2 fds"),
        2
    );
    drop((x4, x5));
    let err0 = recv_with_fds(&b, &mut buf, 0).expect_err("2 fds into max_fds=0 must fail");
    assert_eq!(err0.kind(), ErrorKind::InvalidData);
    assert!(
        err0.to_string().contains("MSG_CTRUNC") || err0.to_string().contains("exceeding max_fds"),
        "{err0}"
    );
    for (i, peer) in [&mut y4, &mut y5].into_iter().enumerate() {
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        assert_eq!(
            peer.read(&mut eof).expect("read peer"),
            0,
            "max_fds=0 excess fd #{i} must be closed on rejection (no FD leak)"
        );
    }
}

// ---------------------------------------------------------------------------
// fs_watch (`SocketWatcher` and `PathWatcher` public contracts)
// ---------------------------------------------------------------------------

#[test]
fn fs_watch_wakes_immediately_on_file_create_modify_and_explicit_wake() {
    let dir = Scratch::new("fsw");
    let sock = dir.0.join("termd-test.sock");
    let log = dir.0.join("termd-test.log");
    fs::write(&log, b"boot\n").unwrap();

    let (mut watcher, wake) = SocketWatcher::new(sock.clone(), Some(log.clone())).unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        for _ in 0..4 {
            watcher.arm();
            let ev = watcher.wait();
            let stop = ev == WatchEvent::Closed;
            let _ = tx.send(ev);
            if stop {
                break;
            }
        }
    });

    wake.trigger();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WatchEvent::Woken
    );

    fs::write(&sock, b"").unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WatchEvent::Changed
    );

    let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
    f.write_all(b"brain started\n").unwrap();
    drop(f);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WatchEvent::Changed
    );

    drop(wake);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WatchEvent::Closed
    );
    handle.join().unwrap();
}

#[test]
fn fs_watch_ignores_unrelated_sibling_files_in_socket_dir() {
    let dir = Scratch::new("sib");
    let sock = dir.0.join("mux.sock");
    let unrelated = dir.0.join("bus.log");

    let (mut watcher, wake) = SocketWatcher::new(sock.clone(), None).unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || loop {
        watcher.arm();
        let ev = watcher.wait();
        let stop = ev == WatchEvent::Closed;
        let _ = tx.send(ev);
        if stop {
            break;
        }
    });

    fs::write(&unrelated, b"line 1\n").unwrap();
    fs::remove_file(&unrelated).unwrap();
    wake.trigger();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WatchEvent::Woken
    );

    fs::write(&sock, b"").unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WatchEvent::Changed
    );

    drop(wake);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        WatchEvent::Closed
    );
    handle.join().unwrap();
}

#[test]
fn path_watcher_emits_zero_idle_or_sibling_wakes_and_wakes_on_real_edit() {
    let dir = Scratch::new("pzi");
    let target = dir.0.join("wall_cells.wgsl");
    let sibling = dir.0.join("unrelated.wgsl");
    fs::write(&target, b"v1").unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let (tx, rx) = mpsc::channel::<()>();
    let (watcher, snap) = PathWatcher::start_with_snapshot(
        "test-path-watch",
        vec![target.clone()],
        Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        }),
    )
    .expect("path watcher should start");
    assert_eq!(snap, vec![Some(b"v1".to_vec())]);

    fs::write(&sibling, b"noise").unwrap();
    fs::remove_file(&sibling).unwrap();
    let identical = dir.0.join(".wall_cells.wgsl.same");
    fs::write(&identical, b"v1").unwrap();
    fs::rename(&identical, &target).unwrap();
    assert!(
        matches!(
            rx.recv_timeout(Duration::from_millis(250)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "idle/sibling/same-content writes must emit zero wakeups"
    );
    assert_eq!(wakes.load(Ordering::SeqCst), 0);

    fs::write(&target, b"v2").unwrap();
    rx.recv_timeout(Duration::from_secs(5))
        .expect("real content change must wake watcher");
    while rx.try_recv().is_ok() {}
    assert!(wakes.load(Ordering::SeqCst) >= 1);

    drop(watcher);
    while rx.try_recv().is_ok() {}
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    let wakes_after_drop = wakes.load(Ordering::SeqCst);
    fs::write(&target, b"v3").unwrap();
    assert_eq!(wakes.load(Ordering::SeqCst), wakes_after_drop);
}

#[test]
fn path_watcher_recovers_after_watched_dir_rename_and_recreate_while_fd_held() {
    let dir = Scratch::new("drec");
    let sub = dir.0.join("sub");
    let moved_sub = dir.0.join("sub.old");
    let cfg = sub.join("config.toml");
    fs::create_dir(&sub).unwrap();
    fs::write(&cfg, b"v1").unwrap();

    let (tx, rx) = mpsc::channel::<()>();
    let watcher = PathWatcher::start(
        "test-dir-recreate",
        vec![cfg.clone()],
        Arc::new(move || {
            let _ = tx.send(());
        }),
    )
    .expect("path watcher should start");

    let _held_dir = fs::File::open(&sub).unwrap();
    fs::rename(&sub, &moved_sub).unwrap();
    fs::create_dir(&sub).unwrap();
    rx.recv_timeout(Duration::from_secs(5))
        .expect("renaming watched dir aside must wake watcher");
    while rx.try_recv().is_ok() {}

    fs::write(&cfg, b"v2").unwrap();
    rx.recv_timeout(Duration::from_secs(5))
        .expect("writing file in recreated dir while old dir fd is held must wake watcher");

    drop(_held_dir);
    drop(watcher);
}

#[test]
fn path_watcher_detects_dangling_symlink_and_symlinked_parent_dir_retarget() {
    let dir = Scratch::new("sym");
    let v1 = dir.0.join("v1");
    let v2 = dir.0.join("v2");
    fs::create_dir(&v1).unwrap();
    fs::create_dir(&v2).unwrap();
    fs::write(v1.join("config.toml"), b"from-v1").unwrap();
    fs::write(v2.join("config.toml"), b"from-v2").unwrap();

    let link_dir = dir.0.join("cfg");
    symlink(&v1, &link_dir).unwrap();
    let watched = link_dir.join("config.toml");

    let (tx, rx) = mpsc::channel::<()>();
    let watcher = PathWatcher::start(
        "test-dir-retarget",
        vec![watched],
        Arc::new(move || {
            let _ = tx.send(());
        }),
    )
    .expect("path watcher should start through symlinked parent dir");

    let staged = dir.0.join("cfg.new");
    symlink(&v2, &staged).unwrap();
    fs::rename(&staged, &link_dir).unwrap();
    rx.recv_timeout(Duration::from_secs(2))
        .expect("retargeting symlinked parent dir must wake watcher");
    while rx.try_recv().is_ok() {}

    fs::write(v2.join("config.toml"), b"from-v2-edit").unwrap();
    rx.recv_timeout(Duration::from_secs(2))
        .expect("edit inside retargeted parent dir must wake watcher");

    drop(watcher);
}
