//! SurfacePort teardown with no read-timeout polling: `Drop` must end every producer
//! thread through socket shutdown, whatever state the producer is in.

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use super::protocol::{write_json_line, HANDSHAKE_TIMEOUT};
use super::tests::PrivateTestDir;
use super::*;
use crate::surface::{PixelFormat, SurfaceMeta, PROTOCOL_VERSION};

/// Shutdown must end a reader, not the Hello deadline: half of it tells the two apart.
const HANG_BOUND: Duration = Duration::from_millis(HANDSHAKE_TIMEOUT.as_millis() as u64 / 2);

struct Rig {
    _dir: PrivateTestDir,
    server: SurfacePortServer,
    ring: PathBuf,
    _writer: FrameRingWriter,
    raw: UnixStream,
    responses: BufReader<UnixStream>,
}

impl Rig {
    fn connect(label: &str) -> Self {
        let dir = PrivateTestDir::new(label);
        let sock = dir.join("s.sock");
        let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind");
        let ring = dir.join("ring.shm");
        let writer = FrameRingWriter::create(&ring, 4, 4, PixelFormat::Bgra8).expect("ring");
        let raw = UnixStream::connect(&sock).expect("connect");
        let responses = BufReader::new(raw.try_clone().expect("clone"));
        Self {
            _dir: dir,
            server,
            ring,
            _writer: writer,
            raw,
            responses,
        }
    }

    fn next_response(&mut self) -> SurfacePortResponse {
        let mut line = String::new();
        self.responses.read_line(&mut line).expect("read response");
        serde_json::from_str(line.trim()).expect("parse response")
    }

    /// Complete Hello and wait for the server's `Connected`.
    fn hello(&mut self) {
        let hello = SurfacePortRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
            meta: SurfaceMeta::default(),
            ring_path: Some(self.ring.to_string_lossy().into_owned()),
            width: 4,
            height: 4,
            format: PixelFormat::Bgra8,
            premultiplied: true,
            client_clipboard_chords: false,
        };
        write_json_line(&mut self.raw, &hello).expect("send Hello");
        assert!(matches!(
            self.next_response(),
            SurfacePortResponse::Welcome { .. }
        ));
        assert!(matches!(
            self.server.recv_event_timeout(HANG_BOUND),
            Some(ExternalSurfaceEvent::Connected { .. })
        ));
    }

    /// Drop the server on another thread; it must return, and the producer must see
    /// its stream end.
    fn drop_server_and_expect_eof(self) {
        let Self {
            _dir,
            server,
            mut responses,
            ..
        } = self;
        let (done_tx, done_rx) = mpsc::channel();
        let dropper = thread::spawn(move || {
            drop(server);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(HANG_BOUND)
            .expect("SurfacePortServer::drop hung on a producer");
        dropper.join().expect("join dropper");
        let mut rest = String::new();
        assert_eq!(responses.read_line(&mut rest).expect("read after drop"), 0);
    }
}

#[test]
fn drop_ends_a_producer_idle_before_hello() {
    let mut rig = Rig::connect("idle-pre");
    // An answered bad line proves the producer thread is reading.
    rig.raw.write_all(b"not json\n").expect("send");
    assert!(matches!(
        rig.next_response(),
        SurfacePortResponse::Error { .. }
    ));
    rig.drop_server_and_expect_eof();
}

#[test]
fn drop_ends_a_producer_idle_after_hello() {
    let mut rig = Rig::connect("idle-post");
    rig.hello();
    rig.drop_server_and_expect_eof();
}

#[test]
fn drop_ends_a_producer_stuck_mid_line() {
    let mut rig = Rig::connect("stuck");
    rig.hello();
    rig.raw
        .write_all(br#"{"type":"Fra"#)
        .expect("send partial line");
    rig.drop_server_and_expect_eof();
}

#[test]
fn drop_after_a_producer_half_closes() {
    let mut rig = Rig::connect("half");
    rig.hello();
    rig.raw.shutdown(Shutdown::Write).expect("half-close");
    assert!(matches!(
        rig.server.recv_event_timeout(HANG_BOUND),
        Some(ExternalSurfaceEvent::Disconnected { .. })
    ));
    rig.drop_server_and_expect_eof();
}

/// The client's reader blocks without a timeout; the server going away ends it.
#[test]
fn client_reader_ends_when_the_server_goes_away() {
    let dir = PrivateTestDir::new("client");
    let sock = dir.join("s.sock");
    let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind");
    let mut client = SurfacePortClient::connect(
        &sock,
        SurfaceMeta::default(),
        4,
        4,
        PixelFormat::Bgra8,
        true,
    )
    .expect("client");
    drop(server);
    assert_eq!(client.recv_response_timeout(HANG_BOUND), None);
    assert!(client.is_disconnected());
}

#[test]
fn default_control_socket_sanitizes_group_name_and_uses_private_runtime_dir() {
    let def = default_control_socket("default").expect("default socket");
    assert_eq!(
        def.file_name().and_then(|s| s.to_str()),
        Some("control-default.sock")
    );
    let empty = default_control_socket("   ").expect("empty falls back to default");
    assert_eq!(empty, def);

    let sanitized = default_control_socket("team/dev:1 work").expect("sanitized group");
    assert_eq!(
        sanitized.file_name().and_then(|s| s.to_str()),
        Some("control-team_dev_1_work.sock")
    );
    let parent = def.parent().expect("socket has parent dir");
    let meta = std::fs::metadata(parent).expect("private runtime dir exists");
    assert_eq!(meta.permissions().mode() & 0o077, 0);
}
