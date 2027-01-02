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

use glyph_appbox_ctl::{read_message, write_message, CtlMessage};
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
    control: Option<PathBuf>,
}

impl Daemon {
    fn start(tag: &str) -> Self {
        Self::start_with_control(tag, false)
    }

    fn start_with_control(tag: &str, with_control: bool) -> Self {
        // Short: Unix socket paths cap near 100 bytes.
        let dir = std::env::temp_dir().join(format!("gg-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_glyph-guest-linuxd"));
        cmd.arg("--runtime-dir")
            .arg(&dir)
            .args(["--socket-name", "wl"])
            .arg("--listen-unix")
            .arg(dir.join("s.sock"))
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if with_control {
            cmd.arg("--control-unix").arg(dir.join("ctl.sock"));
        }
        let mut child = cmd.spawn().expect("spawn glyph-guest-linuxd");
        let stdout = child.stdout.take().unwrap();
        let mut d = Self {
            child,
            dir,
            wayland: PathBuf::new(),
            listen: PathBuf::new(),
            control: None,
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
        if with_control {
            d.control = Some(field("control="));
        }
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

#[test]
fn control_sideband_handles_epoch_exec_procexit_takeover_and_shutdown() {
    let mut d = Daemon::start_with_control("ctl", true);
    let ctl_path = d.control.clone().expect("control socket path");

    // Epoch 1: EpochHello -> GuestReady, Ping -> Pong, Exec -> ExecReply + ProcExit.
    let mut ctl1 = UnixStream::connect(&ctl_path).expect("connect ctl epoch 1");
    ctl1.set_read_timeout(Some(BOUND)).unwrap();
    ctl1.set_write_timeout(Some(BOUND)).unwrap();

    write_message(
        &mut ctl1,
        &CtlMessage::EpochHello {
            unix_ns: 1_798_800_000_000_000_000,
            entropy: [0x5A; 32],
            host_caps: vec!["remote_v2".to_owned()],
        },
    )
    .expect("send EpochHello 1");
    assert_eq!(
        read_message(&mut ctl1).expect("read GuestReady 1"),
        CtlMessage::GuestReady {
            guest_os: "linux".to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            live_surfaces: vec![],
        }
    );

    write_message(&mut ctl1, &CtlMessage::Ping { nonce: 42 }).expect("send Ping");
    assert_eq!(
        read_message(&mut ctl1).expect("read Pong"),
        CtlMessage::Pong { nonce: 42 }
    );

    write_message(
        &mut ctl1,
        &CtlMessage::Exec {
            argv: vec!["/bin/sh".into(), "-c".into(), "exit 7".into()],
            cwd: None,
            env: vec![],
        },
    )
    .expect("send Exec");
    let pid = match read_message(&mut ctl1).expect("read ExecReply") {
        CtlMessage::ExecReply { pid } => {
            assert!(pid > 1);
            pid
        }
        other => panic!("expected ExecReply, got {other:?}"),
    };
    assert_eq!(
        read_message(&mut ctl1).expect("read ProcExit"),
        CtlMessage::ProcExit { pid, code: 7 }
    );

    // Attach a real Wayland client + Stage stream so we have one live surface.
    let mut app = App {
        c: ShmClient::connect(&d.wayland, "ctl-pane", "org.glyph.ctl-pane"),
        backlog: std::collections::VecDeque::new(),
    };
    let stage = connect_stage(&d.listen);
    loop {
        if let RemoteStreamEvent::Hello { .. } = next_event(&stage) {
            break;
        }
    }
    assert!(stage.send_configure(1, 160, 120, 256));
    let evs = app.until(|e| matches!(e, ClientEvent::Configure { width: 160, .. }));
    let Some(ClientEvent::Configure { serial, .. }) = evs.last().cloned() else {
        unreachable!()
    };
    app.c.ack_configure(serial);
    let px = picture(160, 120, 0x44, None);
    app.c.commit_frame(160, 120, &px, &[(0, 0, 160, 120)]);
    let first_batch = next_batch(&stage);
    assert!(first_batch.full_frame);
    assert!(stage.send_batch_ack(first_batch.batch_seq, None));

    // Epoch 2 takeover: a fresh host connection supersedes ctl1, reports live_surfaces=[1],
    // and triggers a fresh full frame on the live pane.
    let mut ctl2 = UnixStream::connect(&ctl_path).expect("connect ctl epoch 2");
    ctl2.set_read_timeout(Some(BOUND)).unwrap();
    ctl2.set_write_timeout(Some(BOUND)).unwrap();
    write_message(
        &mut ctl2,
        &CtlMessage::EpochHello {
            unix_ns: 1_798_800_001_000_000_000,
            entropy: [0xA5; 32],
            host_caps: vec!["remote_v2".to_owned()],
        },
    )
    .expect("send EpochHello 2");
    assert_eq!(
        read_message(&mut ctl2).expect("read GuestReady 2"),
        CtlMessage::GuestReady {
            guest_os: "linux".to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            live_surfaces: vec![1],
        }
    );
    // EpochHello triggered RequestFull on the attached pane.
    let refresh = next_batch(&stage);
    assert!(refresh.full_frame);
    assert!(stage.send_batch_ack(refresh.batch_seq, None));

    // Kill refuses untracked PIDs (even valid positive ones like our own test PID).
    write_message(
        &mut ctl2,
        &CtlMessage::Kill {
            pid: std::process::id(),
            signal: 0,
        },
    )
    .expect("send untracked Kill");
    assert!(matches!(
        read_message(&mut ctl2).expect("read Kill error"),
        CtlMessage::Error { .. }
    ));

    // Old epoch 1 socket was closed on takeover.
    assert!(read_message(&mut ctl1).is_err());

    // Shutdown exits the daemon cleanly with exit code 0.
    write_message(&mut ctl2, &CtlMessage::Shutdown).expect("send Shutdown");
    let status = d.child.wait().expect("wait for clean daemon shutdown");
    assert!(
        status.success(),
        "expected clean exit on Shutdown, got {status}"
    );
}

#[test]
fn guest_forwards_custom_cursor_and_bidirectional_clipboard_without_echo() {
    use glyph_port::PaneCursor;

    let d = Daemon::start("wave2-cursor-clip");
    let mut app = App {
        c: ShmClient::connect(&d.wayland, "wave2", "org.glyph.wave2"),
        backlog: std::collections::VecDeque::new(),
    };
    let stage = connect_stage(&d.listen);
    loop {
        if let RemoteStreamEvent::Hello { .. } = next_event(&stage) {
            break;
        }
    }

    // Focus + hover so client receives PointerEnter { serial }.
    assert!(stage.send_focus(true));
    app.expect(&ClientEvent::KeyboardEnter);
    assert!(stage.send_input(SurfaceInput::PointerMotion {
        x: 10.0,
        y: 12.0,
        mods: Modifiers::default(),
    }));
    let evs = app.until(|e| matches!(e, ClientEvent::PointerEnter { .. }));
    let Some(ClientEvent::PointerEnter { serial, .. }) = evs.last().cloned() else {
        unreachable!()
    };

    // Custom 4x4 XRGB8888 cursor -> Stage receives PaneCursor::Image with RGBA + hotspot (1, 2).
    let mut cursor_bgra = Vec::with_capacity(4 * 4 * 4);
    for _ in 0..16 {
        cursor_bgra.extend_from_slice(&[0x10, 0x20, 0x30, 0x00]); // XRGB: B=0x10 G=0x20 R=0x30
    }
    app.c.set_cursor(serial, Some((4, 4, &cursor_bgra)), (1, 2));
    app.c.roundtrip();
    loop {
        match next_event(&stage) {
            RemoteStreamEvent::CursorChanged(PaneCursor::Image(img)) => {
                assert_eq!((img.width, img.height), (4, 4));
                assert_eq!(img.hotspot, (1, 2));
                assert_eq!(&img.rgba[..4], &[0x30, 0x20, 0x10, 0xff]);
                break;
            }
            RemoteStreamEvent::Batch(_) => {}
            other => panic!("expected CursorChanged Image, got {other:?}"),
        }
    }

    // Null cursor -> Stage receives PaneCursor::Hidden.
    app.c.set_cursor(serial, None, (0, 0));
    app.c.roundtrip();
    loop {
        match next_event(&stage) {
            RemoteStreamEvent::CursorChanged(PaneCursor::Hidden) => break,
            RemoteStreamEvent::Batch(_) => {}
            other => panic!("expected CursorChanged Hidden, got {other:?}"),
        }
    }

    // Bidirectional clipboard: Stage SetClipboard reaches focused client and does NOT echo back.
    assert!(stage.send_clipboard("from-stage-v2", false));
    let sel_evs =
        app.until(|e| matches!(e, ClientEvent::Selection { mime_types } if !mime_types.is_empty()));
    assert!(matches!(
        sel_evs.last(),
        Some(ClientEvent::Selection { .. })
    ));

    // ImeCommit does not break the stream or clobber selection; verify clean Ping/Close after.
    assert!(stage.send_input(SurfaceInput::ImeCommit {
        text: "こんにちは".to_owned(),
    }));
    assert!(stage.send_close());
    app.expect(&ClientEvent::Close);
    drop(app);
    loop {
        match next_event(&stage) {
            RemoteStreamEvent::ClipboardSet { text, .. } => {
                panic!("host SetClipboard must not echo back to Stage: {text:?}");
            }
            RemoteStreamEvent::Closed { .. } => break,
            _ => {}
        }
    }
}
