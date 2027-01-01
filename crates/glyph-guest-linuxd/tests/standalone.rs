//! End to end with no stand-ins: the real `glyph-guest-linuxd` binary (standalone,
//! `--listen-unix`), a real `wl_shm` Wayland client (`glyph_wayland::test_client::ShmClient`) on
//! its compositor socket, and Stage's real `glyph_port::remote::RemoteStreamClient` dialing the
//! stream socket. Walks `Hello` -> `Configure` -> `TileBatch` (carrying the configure ack) ->
//! `Focus` -> `Input` -> partial `TileBatch` -> paste -> blur -> `Close`.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use glyph_port::remote::{RemoteStreamClient, RemoteStreamEvent};
use glyph_port::{Modifiers, PixelBatch, SurfaceInput};
use glyph_wayland::test_client::{ClientEvent, ShmClient};

/// Bound on any one wait: a stuck daemon fails the test instead of hanging it.
const BOUND: Duration = Duration::from_secs(15);

/// The daemon process and its private directory, both gone on drop (panic included). Stops
/// only the PID it started.
struct Daemon {
    child: Child,
    dir: PathBuf,
    wayland: PathBuf,
    listen: PathBuf,
}

impl Daemon {
    fn start(tag: &str) -> Self {
        // Short: Unix socket paths cap near 100 bytes.
        let dir = std::env::temp_dir().join(format!("gg-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_glyph-guest-linuxd"))
            .arg("--runtime-dir")
            .arg(&dir)
            .args(["--socket-name", "wl"])
            .arg("--listen-unix")
            .arg(dir.join("s.sock"))
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn glyph-guest-linuxd");
        let stdout = child.stdout.take().unwrap();
        let mut d = Self {
            child,
            dir,
            wayland: PathBuf::new(),
            listen: PathBuf::new(),
        };
        // The readiness line; EOF (the daemon died) fails here instead of hanging.
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read ready line");
        let field = |k: &str| {
            line.split_whitespace()
                .find_map(|f| f.strip_prefix(k))
                .map(PathBuf::from)
                .unwrap_or_else(|| panic!("no {k} in ready line {line:?}"))
        };
        d.wayland = field("wayland=");
        d.listen = field("listen=");
        d
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn next_event(stage: &RemoteStreamClient) -> RemoteStreamEvent {
    stage
        .recv_event_timeout(BOUND)
        .expect("no remote stream event in time")
}

fn next_batch(stage: &RemoteStreamClient) -> PixelBatch {
    loop {
        match next_event(stage) {
            RemoteStreamEvent::Batch(b) => return b,
            RemoteStreamEvent::Closed { reason } => panic!("stream closed: {reason:?}"),
            _ => {}
        }
    }
}

/// The app client with a backlog: one read may bring events a later step waits for.
struct App {
    c: ShmClient,
    backlog: std::collections::VecDeque<ClientEvent>,
}

impl App {
    /// Events up to and including the first that matches `want` (blocking, bounded).
    fn until(&mut self, want: impl Fn(&ClientEvent) -> bool) -> Vec<ClientEvent> {
        loop {
            if let Some(pos) = self.backlog.iter().position(&want) {
                return self.backlog.drain(..=pos).collect();
            }
            self.backlog.extend(self.c.next_events());
        }
    }

    fn expect(&mut self, want: &ClientEvent) -> Vec<ClientEvent> {
        self.until(|e| e == want)
    }
}

/// XRGB8888 `w x h`, background `bg`, with `rect` (`x, y, w, h`) filled with `fg`.
fn picture(w: u32, h: u32, bg: u8, rect: Option<(u32, u32, u32, u32, u8)>) -> Vec<u8> {
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let v = match rect {
                Some((rx, ry, rw, rh, fg))
                    if (rx..rx + rw).contains(&x) && (ry..ry + rh).contains(&y) =>
                {
                    fg
                }
                _ => bg,
            };
            px.extend_from_slice(&[v, v.wrapping_add(1), v.wrapping_add(2), 0xff]);
        }
    }
    px
}

fn key(code: &str, pressed: bool) -> SurfaceInput {
    SurfaceInput::Key {
        key: String::new(),
        code: Some(code.to_owned()),
        text: None,
        pressed,
        repeat: false,
        mods: Modifiers::default(),
    }
}

fn connect_stage(listen: &Path) -> RemoteStreamClient {
    let s = UnixStream::connect(listen).expect("dial the guest stream socket");
    RemoteStreamClient::from_unix_stream(s, "test-stage".into(), Arc::new(|| {}))
        .expect("stage client")
}

#[test]
fn guest_streams_a_real_wayland_client_to_a_real_stage_client() {
    let d = Daemon::start("e2e");
    let mut app = App {
        c: ShmClient::connect(&d.wayland, "guest-e2e", "org.glyph.guest-e2e"),
        backlog: std::collections::VecDeque::new(),
    };
    let stage = connect_stage(&d.listen);

    // Hello names the toplevel.
    loop {
        match next_event(&stage) {
            RemoteStreamEvent::Hello { meta, version, .. } => {
                assert_eq!(version, 2);
                assert_eq!(meta.title, "guest-e2e");
                assert_eq!(meta.app_id, "org.glyph.guest-e2e");
                break;
            }
            RemoteStreamEvent::Connected => {}
            other => panic!("before Hello: {other:?}"),
        }
    }

    // Stage configures 320x200 @1x; the client sees it, acks, and draws.
    assert!(stage.send_configure(7, 320, 200, 256));
    let evs = app.until(|e| matches!(e, ClientEvent::Configure { width: 320, .. }));
    let Some(ClientEvent::Configure { height, serial, .. }) = evs.last().cloned() else {
        unreachable!()
    };
    assert_eq!(height, 200);
    app.c.ack_configure(serial);
    let first = picture(320, 200, 0x20, None);
    app.c.commit_frame(320, 200, &first, &[(0, 0, 320, 200)]);

    let b = next_batch(&stage);
    assert_eq!((b.width, b.height, b.scale_fp8), (320, 200, 256));
    assert!(b.full_frame);
    assert_eq!(
        b.ack_configure,
        Some(7),
        "the configure ack rides the client's frame"
    );
    let r = &b.rects[0];
    let row = (r.stride as usize) * 5;
    assert_eq!(
        &r.data[row..row + 4],
        &first[(5 * 320 * 4)..(5 * 320 * 4) + 4]
    );
    assert!(stage.send_batch_ack(b.batch_seq, None));

    // Focus and keys reach the client's keyboard.
    assert!(stage.send_focus(true));
    app.expect(&ClientEvent::KeyboardEnter);
    assert!(stage.send_input(key("KeyA", true)));
    assert!(stage.send_input(key("KeyA", false)));
    app.expect(&ClientEvent::Key {
        key: 30,
        pressed: true,
    });
    app.expect(&ClientEvent::Key {
        key: 30,
        pressed: false,
    });

    // A precise damage rect travels as exactly that rect.
    let second = picture(320, 200, 0x20, Some((10, 10, 20, 20, 0x90)));
    app.c.commit_frame(320, 200, &second, &[(10, 10, 20, 20)]);
    let b = next_batch(&stage);
    assert!(!b.full_frame);
    assert_eq!(b.ack_configure, None);
    assert_eq!(b.rects.len(), 1);
    let r = &b.rects[0];
    assert_eq!((r.x, r.y, r.width, r.height), (10, 10, 20, 20));
    assert_eq!(&r.data[..4], &[0x90, 0x91, 0x92, 0xff]);
    assert!(stage.send_batch_ack(b.batch_seq, None));

    // Paste puts the host text on the guest's clipboard (the focused client sees the offer).
    assert!(stage.send_input(SurfaceInput::Paste("from the host".into())));
    let evs =
        app.until(|e| matches!(e, ClientEvent::Selection { mime_types } if !mime_types.is_empty()));
    let Some(ClientEvent::Selection { mime_types }) = evs.last() else {
        unreachable!()
    };
    assert!(
        mime_types.iter().any(|m| m.starts_with("text/plain")),
        "{mime_types:?}"
    );

    // Blur with a key held: the key is released and the keyboard leaves.
    assert!(stage.send_input(key("KeyB", true)));
    app.expect(&ClientEvent::Key {
        key: 48,
        pressed: true,
    });
    assert!(stage.send_focus(false));
    let evs = app.expect(&ClientEvent::KeyboardLeave);
    let released = evs.iter().position(|e| {
        *e == ClientEvent::Key {
            key: 48,
            pressed: false,
        }
    });
    let left = evs.iter().position(|e| *e == ClientEvent::KeyboardLeave);
    assert!(
        released.is_some() && released < left,
        "release before leave: {evs:?}"
    );

    // Stage closes the pane: the client is asked to close; once it goes, the stream ends.
    assert!(stage.send_close());
    app.expect(&ClientEvent::Close);
    drop(app);
    loop {
        if let RemoteStreamEvent::Closed { .. } = next_event(&stage) {
            break;
        }
    }
}

#[test]
fn a_stream_dialed_before_the_toplevel_exists_waits_for_it() {
    let d = Daemon::start("early");
    let stage = connect_stage(&d.listen);
    assert_eq!(next_event(&stage), RemoteStreamEvent::Connected);
    let _app = ShmClient::connect(&d.wayland, "late", "org.glyph.late");
    match next_event(&stage) {
        RemoteStreamEvent::Hello { meta, .. } => assert_eq!(meta.title, "late"),
        other => panic!("expected Hello, got {other:?}"),
    }
}
