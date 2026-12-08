//! Integration tests for `termd-client` against the real `g3d-termd` binary.
//!
//! Safety invariants (`out/WALL-PLAN-2026-11-26.md` & `A-termd-client.md`):
//! - Never connects to namespaces `wall`, `agents`, or `default`.
//! - Every test creates its own isolated `0700` scratch directory `/tmp/g3d-a-<pid>-<n>` (well
//!   under the 100-byte Unix socket limit) and its own namespace `ns-<n>`.
//! - `ScratchDaemon::drop` stops the daemon and removes the scratch directory even on panic.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use termd_client::{
    code, find_termd, ConnectOptions, Create, Error, Event, Key, Mouse, MouseAction, MouseButton,
    Role, Subscribe, TakeOptions, Target, Termd, View,
};

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

const FORBIDDEN_NAMESPACES: [&str; 3] = ["wall", "agents", "default"];

fn require_termd_bin() -> Option<PathBuf> {
    // `find_termd` looks in `$G3D_TERMD_BIN`, beside this binary, in `~/.local/bin` and
    // `~/.cargo/bin`, then on PATH. (Until 2026-11-27 one person's `~/.local/bin` was tried
    // first, by its absolute path, which also made `$G3D_TERMD_BIN` unable to choose another
    // daemon on that machine.)
    match find_termd() {
        Ok(path) => Some(path),
        Err(why) => {
            eprintln!("SKIP termd_live: {why}");
            None
        }
    }
}

struct ScratchDaemon {
    dir: PathBuf,
    ns: String,
    bin: PathBuf,
}

impl ScratchDaemon {
    fn new(tag: &str, bin: PathBuf) -> Self {
        let idx = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let ns = format!("a-{tag}-{idx}");
        assert!(
            !FORBIDDEN_NAMESPACES.contains(&ns.as_str()),
            "refusing forbidden namespace {ns}"
        );
        let dir = PathBuf::from(format!("/tmp/g3d-a-{}-{idx}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .expect("create 0700 scratch dir under /tmp");

        let sock = dir.join(format!("termd-{ns}.sock"));
        assert!(
            sock.as_os_str().len() <= termd_client::MAX_SOCKET_PATH_BYTES,
            "scratch socket {} exceeds 100 bytes",
            sock.display()
        );
        Self { dir, ns, bin }
    }

    fn target(&self) -> Target {
        Target::namespace_in(&self.dir, &self.ns)
    }

    fn connect_options(&self) -> ConnectOptions {
        ConnectOptions {
            termd_bin: Some(self.bin.clone()),
            startup_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(10),
        }
    }

    fn start_client(&self, wake: Box<dyn Fn() + Send>) -> Termd {
        Termd::connect_or_start_with(
            &self.target(),
            "termd-client-it",
            self.connect_options(),
            wake,
        )
        .expect("connect_or_start against scratch g3d-termd")
    }

    fn connect_as(&self, client_name: &str) -> Termd {
        Termd::connect_or_start_with(
            &self.target(),
            client_name,
            self.connect_options(),
            Box::new(|| {}),
        )
        .expect("connect_or_start against scratch g3d-termd")
    }
}

impl Drop for ScratchDaemon {
    fn drop(&mut self) {
        let target = self.target();
        let opts = ConnectOptions {
            termd_bin: Some(self.bin.clone()),
            startup_timeout: Duration::from_secs(1),
            request_timeout: Duration::from_secs(3),
        };
        // The holder's pid, read while it still holds the namespace.
        let sock = self.dir.join(format!("termd-{}.sock", self.ns));
        let holder = holder_pid(&sock);
        if let Ok(cleaner) = Termd::connect_with(&target, "cleanup", opts, Box::new(|| {})) {
            let _ = cleaner.stop();
        }
        // Wait briefly for the socket to disappear; only if the socket is still present (meaning
        // `stop` could not complete) send SIGKILL to the holder pid recorded in `.lock`.
        let deadline = Instant::now() + Duration::from_millis(1500);
        while sock.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        if sock.exists() {
            if let Some(pid) = holder.or_else(|| holder_pid(&sock)) {
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", &pid.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
        // The directory goes once the holder has. It writes its last log lines after it removes
        // its socket, and its logger writes a log that was removed under it anew, so a
        // directory removed while the holder is still leaving can be left behind holding those
        // lines: term-session's live tests, whose cleanup had this shape, left one on
        // 2026-11-27 at a load average of 19.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && holder.is_some_and(process_exists) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The pid in a namespace's lock file: its holder's, while the namespace is held.
fn holder_pid(sock: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(format!("{}.lock", sock.display())).ok()?;
    text.trim().parse().ok().filter(|pid| *pid > 1)
}

/// Whether a process with this pid exists: `kill -0` signals nothing.
fn process_exists(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn fast_create(id: &str, cols: u16, rows: u16, argv: Vec<&str>) -> Create {
    // Pass an empty `env_base` so tests run hermetically and never wait on `launchctl getenv` per create.
    let mut env_base = BTreeMap::new();
    env_base.insert("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into());
    Create {
        id: id.into(),
        argv: Some(argv.into_iter().map(String::from).collect()),
        cols,
        rows,
        cwd: Some("/tmp".into()),
        env_base: Some(env_base),
        ..Create::default()
    }
}

fn wait_for_event<F>(client: &Termd, timeout: Duration, mut pred: F) -> Event
where
    F: FnMut(&Event) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match client.events().recv_timeout(remaining) {
            Ok(ev) => {
                if pred(&ev) {
                    return ev;
                }
                seen.push(ev);
            }
            Err(err) => {
                panic!("timed out waiting for matching event ({err}); earlier events: {seen:?}");
            }
        }
    }
    panic!("timed out waiting for matching event; earlier events: {seen:?}");
}

fn collect_output_until(client: &Termd, handle: u32, needle: &[u8], timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut collected = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match client.events().recv_timeout(remaining) {
            Ok(Event::Output {
                handle: h, bytes, ..
            }) if h == handle => {
                collected.extend_from_slice(&bytes);
                if collected.windows(needle.len()).any(|win| win == needle) {
                    return collected;
                }
            }
            Ok(Event::Repaint {
                handle: h, bytes, ..
            }) if h == handle => {
                collected.extend_from_slice(&bytes);
                if collected.windows(needle.len()).any(|win| win == needle) {
                    return collected;
                }
            }
            Ok(_) => {}
            Err(err) => {
                panic!(
                    "timed out waiting for {:?} ({err}); collected so far: {:?}",
                    String::from_utf8_lossy(needle),
                    String::from_utf8_lossy(&collected)
                );
            }
        }
    }
    panic!(
        "timed out waiting for {:?}; collected: {:?}",
        String::from_utf8_lossy(needle),
        String::from_utf8_lossy(&collected)
    );
}

#[test]
fn handshake_and_list_round_trip() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("ls", bin);
    let client = scratch.start_client(Box::new(|| {}));

    let welcome = client.welcome();
    assert_eq!(welcome.proto[0], 1);
    assert!(
        welcome.proto[1] >= 5,
        "expected protocol >= 1.5, got {:?}",
        welcome.proto
    );
    assert_eq!(welcome.ns.as_deref(), Some(scratch.ns.as_str()));
    for feature in [
        "raw",
        "view",
        "key",
        "paste",
        "mouse",
        "paste_stream",
        "status",
    ] {
        assert!(
            welcome.has_feature(feature),
            "missing feature {feature} in {welcome:?}"
        );
    }

    assert!(client.list().unwrap().is_empty());

    // Also cover a default-env `create` (no `env_base`) so macOS session env setup is exercised.
    let created = client
        .create(&Create {
            id: "t-list".into(),
            argv: Some(vec!["/bin/sleep".into(), "30".into()]),
            cols: 90,
            rows: 28,
            cwd: Some("/tmp".into()),
            ..Create::default()
        })
        .unwrap();
    assert_eq!(created.id, "t-list");
    assert!(created.created);
    assert_eq!((created.cols, created.rows), (90, 28));

    let listed = client.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "t-list");
    assert_eq!(listed[0].handle, created.handle);
    assert_eq!((listed[0].cols, listed[0].rows), (90, 28));
}

#[test]
fn create_subscribe_sees_repaint_then_live_output() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("out", bin);
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let client = scratch.start_client(Box::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));

    // Gate printing on a file in the scratch dir so `subscribe` deterministically lands BEFORE
    // the program prints, proving `Repaint` comes first and the program's print arrives as `Output`.
    let gate = scratch.dir.join("go-print");
    let gate_str = gate.display().to_string();
    let created = client
        .create(&fast_create(
            "t-print",
            80,
            24,
            vec![
                "/bin/sh",
                "-c",
                "while [ ! -f \"$1\" ]; do sleep 0.01; done; printf 'STREAM-MARKER-99\\n'; sleep 30",
                "sh",
                &gate_str,
            ],
        ))
        .unwrap();

    let sub = client
        .subscribe("t-print", Role::Own, Some((80, 24)), 0)
        .unwrap();
    assert_eq!(sub.handle, created.handle);
    assert_eq!(sub.role, Role::Own);

    // First frame for the subscription must be its initial `Repaint`.
    let first = wait_for_event(
        &client,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Repaint { handle, .. } | Event::Output { handle, .. } if *handle == sub.handle),
    );
    assert!(
        matches!(first, Event::Repaint { handle, view: false, cols: 80, rows: 24, .. } if handle == sub.handle),
        "expected initial live Repaint before Output, got {first:?}"
    );

    // Release the program to print now that we are subscribed.
    std::fs::write(&gate, b"go").unwrap();

    let mut output_bytes = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Event::Output { handle, bytes, .. } = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
        {
            if handle == sub.handle {
                output_bytes.extend_from_slice(&bytes);
                if output_bytes
                    .windows(b"STREAM-MARKER-99".len())
                    .any(|w| w == b"STREAM-MARKER-99")
                {
                    break;
                }
            }
        }
    }
    assert!(
        output_bytes
            .windows(b"STREAM-MARKER-99".len())
            .any(|w| w == b"STREAM-MARKER-99"),
        "did not observe STREAM-MARKER-99 in Output frames: {:?}",
        String::from_utf8_lossy(&output_bytes)
    );
    assert!(wakes.load(Ordering::SeqCst) >= 2);
}

#[test]
fn key_events_and_raw_input_reach_echoing_program() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("key", bin);
    let client = scratch.start_client(Box::new(|| {}));

    client
        .create(&fast_create(
            "t-echo",
            80,
            24,
            vec![
                "/bin/sh",
                "-c",
                "printf 'READY\\n'; IFS= read -r line; printf 'ECHO:%s:\\n' \"$line\"; IFS= read -r raw; printf 'RAW:%s:\\n' \"$raw\"; sleep 10",
            ],
        ))
        .unwrap();
    let sub = client
        .subscribe("t-echo", Role::Own, Some((80, 24)), 0)
        .unwrap();
    collect_output_until(&client, sub.handle, b"READY", Duration::from_secs(5));

    for ch in ['h', 'i'] {
        let s = ch.to_string();
        client
            .key(
                sub.handle,
                &Key {
                    code: format!("Key{}", ch.to_ascii_uppercase()),
                    key: s.clone(),
                    text: s,
                    ..Key::default()
                },
            )
            .unwrap();
    }
    client
        .key(
            sub.handle,
            &Key {
                code: "Enter".into(),
                key: "Enter".into(),
                ..Key::default()
            },
        )
        .unwrap();

    collect_output_until(&client, sub.handle, b"ECHO:hi:", Duration::from_secs(5));

    client.input(sub.handle, b"rawbytes\r").unwrap();
    collect_output_until(
        &client,
        sub.handle,
        b"RAW:rawbytes:",
        Duration::from_secs(5),
    );
}

#[test]
fn resize_and_take_produce_size_events() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("sz", bin);
    let owner = scratch.start_client(Box::new(|| {}));
    let attach_client = Termd::connect_with(
        &scratch.target(),
        "second-client",
        scratch.connect_options(),
        Box::new(|| {}),
    )
    .unwrap();

    owner
        .create(&fast_create("t-size", 80, 24, vec!["/bin/sleep", "30"]))
        .unwrap();
    let own_sub = owner
        .subscribe("t-size", Role::Own, Some((80, 24)), 0)
        .unwrap();
    let att_sub = attach_client
        .subscribe("t-size", Role::Attach, None, 0)
        .unwrap();

    // Non-owner resize must fail with `not_owner`.
    let resize_err = attach_client.resize(att_sub.handle, 100, 30).unwrap_err();
    assert!(resize_err.is_code(code::NOT_OWNER), "got {resize_err:?}");

    owner.resize(own_sub.handle, 110, 35).unwrap();
    let size_ev = wait_for_event(
        &owner,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Size { handle, cols: 110, rows: 35, .. } if *handle == own_sub.handle),
    );
    assert!(matches!(
        size_ev,
        Event::Size {
            cols: 110,
            rows: 35,
            ..
        }
    ));

    // `take` from the attach client demotes the first owner and resizes in one step.
    let new_role = attach_client.take(att_sub.handle, Some((120, 42))).unwrap();
    assert_eq!(new_role, Role::Own);
    wait_for_event(
        &owner,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Role { handle, role: Role::Attach, .. } if *handle == own_sub.handle),
    );
    wait_for_event(
        &attach_client,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Size { handle, cols: 120, rows: 42, .. } if *handle == att_sub.handle),
    );
}

#[test]
fn paste_covers_safe_unsafe_and_multi_megabyte_chunked_streams() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("pst", bin);
    let client = scratch.start_client(Box::new(|| {}));

    let sink_file = scratch.dir.join("pasted.bin");
    let sink_str = sink_file.display().to_string();
    // Raw tty (`stty raw -echo`) avoids macOS's 1023-byte `MAX_CANON` line limit and reads 2.3 MiB whole.
    client
        .create(&fast_create(
            "t-paste",
            80,
            24,
            vec![
                "/bin/sh",
                "-c",
                "stty raw -echo; printf 'PASTE-READY\\n'; head -c 2400000 > \"$1\"; printf 'PASTE-DONE\\n'; sleep 10",
                "sh",
                &sink_str,
            ],
        ))
        .unwrap();
    let sub = client
        .subscribe("t-paste", Role::Own, Some((80, 24)), 0)
        .unwrap();
    collect_output_until(&client, sub.handle, b"PASTE-READY", Duration::from_secs(5));

    // Unbracketed newline with `allow_unsafe = false` must be refused with `unsafe_paste`.
    let unsafe_err = client
        .paste_checked(sub.handle, "line1\nline2", false)
        .unwrap_err();
    assert!(unsafe_err.is_code(code::UNSAFE_PASTE), "got {unsafe_err:?}");

    // 2,400,000 bytes (> 2 x 1 MiB chunk cap) exercises protocol 1.5 `more: true` chunk streaming!
    let mut payload = String::with_capacity(2_400_000);
    for idx in 0..40_000usize {
        use std::fmt::Write as _;
        let _ = write!(
            &mut payload,
            "chunk-row-{idx:05}-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH"
        );
    }
    assert_eq!(payload.len(), 2_400_000);

    client.paste(sub.handle, &payload).unwrap();
    collect_output_until(&client, sub.handle, b"PASTE-DONE", Duration::from_secs(15));

    let on_disk = std::fs::read_to_string(&sink_file).unwrap();
    assert_eq!(on_disk.len(), payload.len());
    assert_eq!(on_disk, payload);
}

#[test]
fn mouse_view_scrollback_unsubscribe_and_status_follow_work() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("misc", bin);
    let client = scratch.start_client(Box::new(|| {}));

    // Enable SGR mouse reporting (`?1000h?1006h`), print 40 lines to populate scrollback on a
    // 10-row screen, then print back the first mouse sequence read.
    client
        .create(&fast_create(
            "t-misc",
            60,
            10,
            vec![
                "/bin/sh",
                "-c",
                "stty raw -echo; i=1; while [ $i -le 35 ]; do printf 'LINE-%02d\\r\\n' $i; i=$((i+1)); done; printf '\\033[?1000h\\033[?1006hMOUSE-READY\\r\\n'; dd bs=1 count=9 2>/dev/null | od -An -tx1; sleep 10",
            ],
        ))
        .unwrap();
    let sub = client
        .subscribe("t-misc", Role::Own, Some((60, 10)), 0)
        .unwrap();
    collect_output_until(&client, sub.handle, b"MOUSE-READY", Duration::from_secs(5));

    // Scroll back 5 rows and observe a view repaint (`view: true`), then return `Live`.
    let view_back = client.view(sub.handle, View::Delta(5)).unwrap();
    assert!(
        view_back.offset > 0 && view_back.max >= view_back.offset,
        "got {view_back:?}"
    );
    wait_for_event(
        &client,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Repaint { handle, view: true, .. } if *handle == sub.handle),
    );

    let view_live = client.view(sub.handle, View::Live).unwrap();
    assert_eq!(view_live.offset, 0);
    wait_for_event(
        &client,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Repaint { handle, view: false, .. } if *handle == sub.handle),
    );

    // Send a left mouse press at (2, 3) -> SGR `ESC [ < 0 ; 3 ; 4 M` (9 bytes, ending in `4d`).
    client
        .mouse(
            sub.handle,
            &Mouse {
                action: MouseAction::Press,
                button: MouseButton::Left,
                col: 2.0,
                row: 3.0,
                mods: Vec::new(),
            },
        )
        .unwrap();
    collect_output_until(&client, sub.handle, b"1b", Duration::from_secs(5));

    // `status_follow` immediately pushes one `Event::Status` document naming our terminal.
    let interval = client.status_follow(Some(250)).unwrap();
    assert!(interval >= 250);
    let status_ev = wait_for_event(&client, Duration::from_secs(5), |ev| {
        matches!(ev, Event::Status(_))
    });
    if let Event::Status(doc) = status_ev {
        let terms = doc["terminals"]
            .as_array()
            .expect("terminals array in status");
        assert!(terms.iter().any(|t| t["id"] == "t-misc"));
    }
    client.status_unfollow().unwrap();
    client.unsubscribe(sub.handle).unwrap();
}

#[test]
fn kill_ends_in_exit_and_closed() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("kill", bin);
    let client = scratch.start_client(Box::new(|| {}));

    client
        .create(&fast_create("t-kill", 80, 24, vec!["/bin/sleep", "60"]))
        .unwrap();
    let sub = client
        .subscribe("t-kill", Role::Own, Some((80, 24)), 0)
        .unwrap();

    client.kill("t-kill").unwrap();

    let mut saw_exit = false;
    let mut saw_closed = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_closed && Instant::now() < deadline {
        match client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
        {
            Event::Exit { handle, .. } if handle == sub.handle => saw_exit = true,
            Event::Closed { handle } if handle == sub.handle => {
                assert!(saw_exit, "Exit must precede Closed");
                saw_closed = true;
            }
            _ => {}
        }
    }
    assert!(saw_closed, "expected Closed event after kill");
    assert!(client.list().unwrap().is_empty());
}

#[test]
fn two_threads_make_requests_while_output_streams() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("conc", bin);
    let client = scratch.start_client(Box::new(|| {}));

    client
        .create(&fast_create(
            "t-stream",
            80,
            24,
            vec![
                "/bin/sh",
                "-c",
                "i=0; while [ $i -lt 400 ]; do printf 'STREAM-LINE-%04d-xxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n' $i; i=$((i+1)); done; printf 'STREAM-FINISHED\\n'; sleep 10",
            ],
        ))
        .unwrap();
    let sub = client
        .subscribe("t-stream", Role::Own, Some((80, 24)), 0)
        .unwrap();

    let handle_a = client.handle();
    let handle_b = client.handle();

    let thread_a = std::thread::spawn(move || {
        for _ in 0..25 {
            let terms = handle_a.list().unwrap();
            assert_eq!(terms.len(), 1);
            assert_eq!(terms[0].id, "t-stream");
        }
    });

    let sub_handle = sub.handle;
    let thread_b = std::thread::spawn(move || {
        for step in 0..25u16 {
            handle_b.ping().unwrap();
            if step % 5 == 0 {
                handle_b.repaint(sub_handle).unwrap();
            }
        }
    });

    collect_output_until(
        &client,
        sub.handle,
        b"STREAM-FINISHED",
        Duration::from_secs(10),
    );
    thread_a.join().unwrap();
    thread_b.join().unwrap();
}

#[test]
fn rides_daemon_upgrade_restart_resubscribing_and_continuing() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("upg", bin.clone());
    let client = scratch.start_client(Box::new(|| {}));

    let gen_before = client.welcome().generation.unwrap_or(1);
    client
        .create(&fast_create(
            "t-survive",
            80,
            24,
            vec![
                "/bin/sh",
                "-c",
                "printf 'BOOTED\\n'; while IFS= read -r line; do printf 'SURVIVED:%s:\\n' \"$line\"; done",
            ],
        ))
        .unwrap();
    let sub = client
        .subscribe("t-survive", Role::Own, Some((80, 24)), 0)
        .unwrap();
    collect_output_until(&client, sub.handle, b"BOOTED", Duration::from_secs(5));

    // Trigger an engine upgrade via a separate control connection so our main client experiences
    // `ERROR restart` exactly as the live wall does when `g3d upgrade` runs.
    let upgrader = Termd::connect_with(
        &scratch.target(),
        "upgrader",
        scratch.connect_options(),
        Box::new(|| {}),
    )
    .unwrap();
    let accepted_gen = upgrader.upgrade(Some(&bin), false).unwrap();
    assert_eq!(accepted_gen, gen_before);
    drop(upgrader);

    // Wait for `Event::Reconnecting`, then `Event::Reconnected`, then the fresh `Event::Repaint`.
    let reconning = wait_for_event(&client, Duration::from_secs(10), |ev| {
        matches!(ev, Event::Reconnecting { .. })
    });
    assert!(
        matches!(reconning, Event::Reconnecting { planned: true, .. }),
        "expected planned Event::Reconnecting on upgrade, got {reconning:?}"
    );
    let reconn_ev = wait_for_event(&client, Duration::from_secs(10), |ev| {
        matches!(ev, Event::Reconnected { .. })
    });
    match reconn_ev {
        Event::Reconnected {
            restart,
            generation,
            ..
        } => {
            assert!(restart, "expected planned restart=true on upgrade");
            assert!(
                generation.unwrap_or(0) > gen_before,
                "expected generation > {gen_before}, got {generation:?}"
            );
        }
        other => panic!("unexpected event {other:?}"),
    }

    wait_for_event(
        &client,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Repaint { handle, .. } if *handle == sub.handle),
    );

    // Verify the terminal is still alive and taking input on the new brain generation!
    client.paste(sub.handle, "after-upgrade\n").unwrap();
    collect_output_until(
        &client,
        sub.handle,
        b"SURVIVED:after-upgrade:",
        Duration::from_secs(5),
    );
}

#[test]
fn rides_unplanned_brain_crash_and_restores_subscription() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("crash", bin);
    let client = scratch.start_client(Box::new(|| {}));

    let welcome = client.welcome();
    let brain_pid = welcome.pid.expect("WELCOME carries brain pid");
    let holder_pid = welcome.holder.as_ref().expect("WELCOME carries holder").pid;
    assert_ne!(brain_pid, holder_pid);

    client
        .create(&fast_create(
            "t-crash",
            80,
            24,
            vec![
                "/bin/sh",
                "-c",
                "printf 'CRASH-BOOT\\n'; while IFS= read -r line; do printf 'AFTER-CRASH:%s:\\n' \"$line\"; done",
            ],
        ))
        .unwrap();
    let sub = client
        .subscribe("t-crash", Role::Own, Some((80, 24)), 0)
        .unwrap();
    collect_output_until(&client, sub.handle, b"CRASH-BOOT", Duration::from_secs(5));

    // Kill ONLY the brain with SIGKILL; the holder stays alive and spawns brain generation 2.
    let status = Command::new("/bin/kill")
        .args(["-KILL", &brain_pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());

    let reconning = wait_for_event(&client, Duration::from_secs(10), |ev| {
        matches!(ev, Event::Reconnecting { .. })
    });
    assert!(
        matches!(reconning, Event::Reconnecting { planned: false, .. }),
        "expected unplanned Event::Reconnecting on crash, got {reconning:?}"
    );
    let reconn_ev = wait_for_event(&client, Duration::from_secs(10), |ev| {
        matches!(ev, Event::Reconnected { .. })
    });
    assert_eq!(
        reconn_ev,
        Event::Reconnected {
            restart: false,
            instance: welcome.instance.clone(),
            generation: Some(2),
        }
    );

    wait_for_event(
        &client,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Repaint { handle, .. } if *handle == sub.handle),
    );

    client.paste(sub.handle, "still-here\n").unwrap();
    collect_output_until(
        &client,
        sub.handle,
        b"AFTER-CRASH:still-here:",
        Duration::from_secs(5),
    );
}

/// The `g3d` CLI beside the daemon under test, run against the scratch namespace alone
/// (`G3D_TERMD_DIR` is the scratch directory, `--ns` the scratch namespace).
fn g3d_in(scratch: &ScratchDaemon, verb: &[&str]) -> std::process::Output {
    let g3d = scratch.bin.with_file_name("g3d");
    assert!(g3d.is_file(), "no g3d CLI beside {}", scratch.bin.display());
    Command::new(g3d)
        .env("G3D_TERMD_DIR", &scratch.dir)
        .env_remove("G3D_TERMD_SOCKET")
        .arg("--ns")
        .arg(&scratch.ns)
        .args(verb)
        .output()
        .expect("run g3d")
}

/// What a client subscribed to a terminal sees when `g3d stop` ends its namespace
/// (PROTOCOL.md 1.6, "A namespace that leaves").
struct StopOutcome {
    /// The `Event::Disconnected` the client got.
    event: Event,
    /// From `g3d stop` returning to the daemon removing its socket, which it does as it
    /// tells its connections: the daemon's own time to end its terminals.
    daemon_took: Duration,
    /// From the socket leaving to that event (zero when the event was first): the client's.
    after_notice: Duration,
    /// From starting `g3d stop` to that event.
    after_asking: Duration,
    /// The last status document's `daemon.exiting`, for a client that follows status.
    saw_exiting_document: bool,
    /// Connections made to the namespace's socket path in the 700 ms after it left: a
    /// reconnect attempt (the first comes 100 ms after a close) would be one.
    reconnect_attempts: usize,
}

fn stop_while_subscribed(tag: &str, follow_status: bool) -> Option<StopOutcome> {
    use std::os::unix::net::UnixListener;

    let bin = require_termd_bin()?;
    let scratch = ScratchDaemon::new(tag, bin);
    let client = scratch.start_client(Box::new(|| {}));
    client
        .create(&fast_create(
            "t-stop",
            80,
            24,
            vec!["/bin/sh", "-c", "printf 'UP\\n'; exec sleep 60"],
        ))
        .unwrap();
    let sub = client
        .subscribe("t-stop", Role::Own, Some((80, 24)), 0)
        .unwrap();
    collect_output_until(&client, sub.handle, b"UP", Duration::from_secs(5));
    if follow_status {
        client.status_follow(Some(500)).unwrap();
        wait_for_event(&client, Duration::from_secs(5), |ev| {
            matches!(ev, Event::Status(_))
        });
    }

    let sock = scratch.dir.join(format!("termd-{}.sock", scratch.ns));
    let asked = Instant::now();
    let stop = g3d_in(&scratch, &["stop"]);
    let stopped = Instant::now();
    assert!(
        stop.status.success(),
        "g3d stop: {}",
        String::from_utf8_lossy(&stop.stderr)
    );

    // The daemon removes its socket as it tells its connections. Listen in its place as soon
    // as it has: any reconnect the client tries lands here and is counted. Meanwhile watch
    // the client's events, to time its verdict against the socket leaving.
    let mut saw_exiting_document = false;
    let mut gone: Option<(Instant, UnixListener)> = None;
    let mut heard: Option<(Instant, Event)> = None;
    let give_up = Instant::now() + Duration::from_secs(8);
    while gone.is_none() || heard.is_none() {
        assert!(
            Instant::now() < give_up,
            "8 s after g3d stop: socket gone: {}, Disconnected: {:?}",
            gone.is_some(),
            heard.as_ref().map(|(_, ev)| ev)
        );
        if gone.is_none() && !sock.exists() {
            let listener = UnixListener::bind(&sock).expect("listen where the namespace was");
            listener.set_nonblocking(true).unwrap();
            gone = Some((Instant::now(), listener));
        }
        match client.events().try_recv() {
            Ok(Event::Status(doc)) => saw_exiting_document |= doc["daemon"]["exiting"] == true,
            Ok(ev @ Event::Disconnected { .. }) => heard = Some((Instant::now(), ev)),
            Ok(_) => {}
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_micros(200));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                // The reader ends once it has sent `Disconnected`, so a closed channel after
                // that event is the expected end. The socket can still be there then: the
                // brain tells its connections while the holder, another process, removes it.
                assert!(
                    heard.is_some(),
                    "the client's event channel closed with no Disconnected event"
                );
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }
    let (gone_at, listener) = gone.expect("the loop ends with both");
    let (heard_at, event) = heard.expect("the loop ends with both");

    std::thread::sleep(Duration::from_millis(700));
    let mut reconnect_attempts = 0;
    while listener.accept().is_ok() {
        reconnect_attempts += 1;
    }
    // Before `scratch` drops: its cleanup dials this path, and nothing must answer.
    drop(listener);
    let _ = std::fs::remove_file(&sock);

    Some(StopOutcome {
        event,
        daemon_took: gone_at.saturating_duration_since(stopped),
        after_notice: heard_at.saturating_duration_since(gone_at),
        after_asking: heard_at.saturating_duration_since(asked),
        saw_exiting_document,
        reconnect_attempts,
    })
}

#[test]
fn stop_ends_a_subscribed_client_at_once_with_the_daemons_message() {
    let Some(out) = stop_while_subscribed("exit", false) else {
        return;
    };
    println!(
        "[1.6 exiting] g3d stop while subscribed: {:?} · {:.1} ms after the daemon's notice (the daemon took {} ms after stop returned; {} ms after stop was asked) · {} reconnect attempt(s)",
        out.event,
        out.after_notice.as_secs_f64() * 1e3,
        out.daemon_took.as_millis(),
        out.after_asking.as_millis(),
        out.reconnect_attempts
    );
    let Event::Disconnected {
        restart,
        code,
        message,
    } = &out.event
    else {
        panic!("expected Disconnected, got {:?}", out.event);
    };
    assert!(!restart, "a namespace that left is not a restart");
    assert_eq!(code.as_deref(), Some(code::EXITING));
    // `ERROR exiting` carries the cause; the client passes it on as it came.
    assert!(
        message.contains("stop") && !message.starts_with("exiting:"),
        "expected the daemon's own message, got {message:?}"
    );
    assert_eq!(out.reconnect_attempts, 0, "no reconnect after `exiting`");
    assert!(
        out.after_notice <= Duration::from_millis(100),
        "Disconnected {:?} after the daemon's notice",
        out.after_notice
    );
}

#[test]
fn stop_ends_a_status_follower_at_once_too() {
    // The wall's shape: `term_session::Sessions` follows the status document on the
    // connection it subscribes on. A follower gets no `ERROR exiting`: its notice is a last
    // document with `daemon.exiting: true`, and then the close.
    let Some(out) = stop_while_subscribed("exitf", true) else {
        return;
    };
    println!(
        "[1.6 exiting, status follower] g3d stop while subscribed: {:?} · {:.1} ms after the daemon's notice (the daemon took {} ms after stop returned; {} ms after stop was asked) · exiting document seen: {} · {} reconnect attempt(s)",
        out.event,
        out.after_notice.as_secs_f64() * 1e3,
        out.daemon_took.as_millis(),
        out.after_asking.as_millis(),
        out.saw_exiting_document,
        out.reconnect_attempts
    );
    assert!(
        out.saw_exiting_document,
        "a follower's last document says exiting"
    );
    let Event::Disconnected {
        restart,
        code,
        message,
    } = &out.event
    else {
        panic!("expected Disconnected, got {:?}", out.event);
    };
    assert!(!restart, "a namespace that left is not a restart");
    assert_eq!(code.as_deref(), Some(code::EXITING));
    assert!(
        message.contains("left on purpose"),
        "expected the client to say the namespace left, got {message:?}"
    );
    assert_eq!(
        out.reconnect_attempts, 0,
        "no reconnect after `daemon.exiting`"
    );
    assert!(
        out.after_notice <= Duration::from_millis(100),
        "Disconnected {:?} after the daemon's notice",
        out.after_notice
    );
}

#[test]
fn g3d_upgrade_of_the_brain_alone_still_reconnects() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("upcli", bin);
    let client = scratch.start_client(Box::new(|| {}));
    let gen_before = client.welcome().generation.unwrap_or(1);
    client
        .create(&fast_create(
            "t-up",
            80,
            24,
            vec![
                "/bin/sh",
                "-c",
                "printf 'BOOTED\\n'; while IFS= read -r line; do printf 'SURVIVED:%s:\\n' \"$line\"; done",
            ],
        ))
        .unwrap();
    let sub = client
        .subscribe("t-up", Role::Own, Some((80, 24)), 0)
        .unwrap();
    collect_output_until(&client, sub.handle, b"BOOTED", Duration::from_secs(5));
    client.status_follow(Some(500)).unwrap();

    let asked = Instant::now();
    let upgrade = g3d_in(&scratch, &["upgrade"]);
    assert!(
        upgrade.status.success(),
        "g3d upgrade: {}",
        String::from_utf8_lossy(&upgrade.stderr)
    );

    let mut exiting_document = false;
    let reconn_ev = wait_for_event(&client, Duration::from_secs(10), |ev| {
        if let Event::Status(doc) = ev {
            exiting_document |= doc["daemon"]["exiting"] == true;
        }
        assert!(
            !matches!(ev, Event::Disconnected { .. }),
            "a brain upgrade must not end the client: {ev:?}"
        );
        matches!(ev, Event::Reconnected { .. })
    });
    println!(
        "[1.6 upgrade] g3d upgrade (brain only) while subscribed: {reconn_ev:?} · {} ms after it was asked",
        asked.elapsed().as_millis()
    );
    assert!(!exiting_document, "an upgrade is not a namespace leaving");
    match reconn_ev {
        Event::Reconnected {
            restart,
            generation,
            ..
        } => {
            assert!(restart, "expected planned restart=true on upgrade");
            assert!(
                generation.unwrap_or(0) > gen_before,
                "expected generation > {gen_before}, got {generation:?}"
            );
        }
        other => panic!("unexpected event {other:?}"),
    }
    wait_for_event(
        &client,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Repaint { handle, .. } if *handle == sub.handle),
    );
    client.paste(sub.handle, "after-upgrade\n").unwrap();
    collect_output_until(
        &client,
        sub.handle,
        b"SURVIVED:after-upgrade:",
        Duration::from_secs(5),
    );
}

#[test]
fn target_namespace_honours_g3d_termd_dir_env_in_subprocess() {
    // Child entrypoint when invoked with `TERMD_ENV_CHILD_DIR`.
    if let Ok(child_dir) = std::env::var("TERMD_ENV_CHILD_DIR") {
        let dir_path = Path::new(&child_dir);
        assert_eq!(termd_client::paths::socket_dir(), dir_path);
        let client =
            Termd::connect_or_start(&Target::namespace("env-sub"), "env-child", Box::new(|| {}))
                .expect("connect_or_start with G3D_TERMD_DIR");
        assert!(dir_path.join("termd-env-sub.sock").exists());
        assert!(client.list().unwrap().is_empty());
        client.stop().unwrap();
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "ENV_CHILD_OK");
        return;
    }

    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("env", bin);
    let current_test_exe = std::env::current_exe().unwrap();
    let output = Command::new(current_test_exe)
        .args([
            "--exact",
            "target_namespace_honours_g3d_termd_dir_env_in_subprocess",
            "--nocapture",
        ])
        .env("G3D_TERMD_DIR", &scratch.dir)
        .env("TERMD_ENV_CHILD_DIR", &scratch.dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("ENV_CHILD_OK"),
        "subprocess failed ({}): stdout={stdout}\nstderr={stderr}",
        output.status
    );
    let _ = Error::Start(String::new());
    let _ = Subscribe::raw("x", Role::Watch);
}

#[test]
fn protocol_1_9_live_leases_if_vacant_release_viewport_sync_and_owner_writer() {
    let Some(bin) = require_termd_bin() else {
        return;
    };
    let scratch = ScratchDaemon::new("p19", bin);
    let owner = scratch.connect_as("wall-a");
    if !owner.welcome().has_feature("transient_take") {
        // Older g3d-termd (< 1.9) on this machine; skip cleanly.
        return;
    }

    owner
        .create(&Create {
            id: "t19".into(),
            argv: Some(vec!["/bin/sh".into(), "-c".into(), "cat".into()]),
            cols: 100,
            rows: 30,
            ..Create::default()
        })
        .unwrap();
    let own_sub = owner.subscribe("t19", Role::Own, None, 0).unwrap();
    wait_for_event(
        &owner,
        Duration::from_secs(5),
        |ev| matches!(ev, Event::Repaint { handle, .. } if *handle == own_sub.handle),
    );

    let listed = owner.list().unwrap();
    let info = listed.iter().find(|t| t.id == "t19").expect("t19 in list");
    assert_eq!(
        info.owner
            .as_ref()
            .map(|o| (o.client.as_str(), o.transient)),
        Some(("wall-a", false))
    );

    let viewer = scratch.connect_as("viewer-b");
    let view_sub = viewer.subscribe("t19", Role::Attach, None, 0).unwrap();
    wait_for_event(&viewer, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            Event::Owner { handle, owner: Some(o) }
                if *handle == view_sub.handle && o.client == "wall-a" && !o.transient
        )
    });

    // `if_vacant: true` must refuse with `code::OWNED` + `OwnerInfo` and leave size untouched.
    let refused = viewer
        .take_with(
            view_sub.handle,
            &TakeOptions {
                size: Some((50, 20)),
                if_vacant: true,
                transient: true,
                ..TakeOptions::default()
            },
        )
        .expect_err("if_vacant must fail while wall-a owns");
    assert!(refused.is_code(code::OWNED), "got {refused:?}");
    assert_eq!(refused.owner().map(|o| o.client.as_str()), Some("wall-a"));
    let still_100 = owner
        .list()
        .unwrap()
        .into_iter()
        .find(|t| t.id == "t19")
        .unwrap();
    assert_eq!((still_100.cols, still_100.rows), (100, 30));

    // Transient take resizes to 50x20, returns generation + lease, and notifies wall-a.
    let taken = viewer
        .take_with(
            view_sub.handle,
            &TakeOptions {
                size: Some((50, 20)),
                transient: true,
                ..TakeOptions::default()
            },
        )
        .unwrap();
    assert_eq!(taken.role, Role::Own);
    assert_eq!(taken.transient, Some(true));
    assert_eq!((taken.cols, taken.rows), (Some(50), Some(20)));
    let token = taken
        .lease
        .clone()
        .expect("transient take returns lease token");
    assert!(taken.generation.unwrap_or(0) >= 1);

    wait_for_event(&owner, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            Event::Owner { handle, owner: Some(o) }
                if *handle == own_sub.handle && o.client == "viewer-b" && o.transient
        )
    });
    wait_for_event(&owner, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            Event::Size { handle, cols: 50, rows: 20, .. } if *handle == own_sub.handle
        )
    });

    // Advisory viewport + interactive input + sync barrier -> owner sees EVENT writer.
    viewer.viewport(view_sub.handle, 64, 22).unwrap();
    viewer.input(view_sub.handle, b"hi\n").unwrap();
    let sync_rep = viewer.sync(view_sub.handle).unwrap();
    let _ = sync_rep.seq;
    wait_for_event(&owner, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            Event::Writer { handle, writer: Some(w) }
                if *handle == own_sub.handle && w.client == "viewer-b"
        )
    });

    // EOF drop restores 100x30 immediately and reinstates wall-a.
    drop(viewer);
    wait_for_event(&owner, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            Event::Role { handle, role: Role::Own, .. } if *handle == own_sub.handle
        )
    });
    wait_for_event(&owner, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            Event::Size { handle, cols: 100, rows: 30, .. } if *handle == own_sub.handle
        )
    });

    // Same-generation recall with `lease` + `recall: true` reclaims without prompting even after
    // wall-a was automatically reinstated, then explicit `release` restores & invalidates `last_lease`.
    let viewer2 = scratch.connect_as("viewer-b");
    let sub2 = viewer2.subscribe("t19", Role::Attach, None, 0).unwrap();
    let recalled = viewer2
        .take_with(
            sub2.handle,
            &TakeOptions {
                size: Some((50, 20)),
                if_vacant: true,
                transient: true,
                lease: Some(token.clone()),
                recall: true,
            },
        )
        .expect("same-generation lease recall must succeed");
    assert_eq!(recalled.role, Role::Own);
    assert_eq!((recalled.cols, recalled.rows), (Some(50), Some(20)));

    let released = viewer2
        .release(sub2.handle, None)
        .expect("explicit release");
    assert_eq!(
        (released.role, released.cols, released.rows),
        (Role::Attach, Some(100), Some(30))
    );
    let stale_recall = viewer2
        .take_with(
            sub2.handle,
            &TakeOptions {
                size: Some((50, 20)),
                if_vacant: true,
                transient: true,
                lease: Some(token),
                recall: true,
            },
        )
        .expect_err("explicit release must clear last_lease");
    assert!(stale_recall.is_code(code::NO_LEASE), "got {stale_recall:?}");
}
