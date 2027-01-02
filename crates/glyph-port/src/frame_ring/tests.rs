//! Unit and end-to-end tests for SHM frame ring slots, security validation, and SurfacePort streaming.

use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

use super::protocol::{read_line_persistent, write_json_line, LineRead};
use super::*;
use crate::surface::{PixelFormat, SurfaceInput, SurfaceMeta, PROTOCOL_VERSION};

fn temp_path(label: &str, ext: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!(
        "/tmp/glyph-port-test-{label}-{}-{n}.{ext}",
        std::process::id()
    ))
}

fn solid_rgba(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
    let count = (w as usize) * (h as usize);
    let mut out = Vec::with_capacity(count * 4);
    for _ in 0..count {
        out.extend_from_slice(&px);
    }
    out
}

#[test]
fn frame_ring_three_slot_wraparound_and_state_transitions() {
    let path = temp_path("wrap", "shm");
    let mut writer = FrameRingWriter::create(&path, 8, 4, PixelFormat::Rgba8).expect("create ring");
    let reader = FrameRingReader::open(&path).expect("open ring");

    assert_eq!(reader.width(), 8);
    assert_eq!(reader.height(), 4);
    assert_eq!(reader.stride(), 32);
    assert_eq!(reader.format(), PixelFormat::Rgba8);
    assert!(reader.read_latest().expect("empty read").is_none());

    for i in 0u8..7 {
        let px = [i, i.wrapping_mul(10), 200u8.wrapping_sub(i), 255];
        let expected = solid_rgba(8, 4, px);
        let (slot, serial) = writer.write_frame(&expected).expect("write frame");
        assert_eq!(slot, (i as usize) % RING_SLOTS);
        assert_eq!(serial, u64::from(i) + 1);
        assert_eq!(reader.slot_state(slot), Some(RingSlotState::Ready));

        let (frame, read_serial) = reader
            .read_latest()
            .expect("read_latest")
            .expect("frame present");
        assert_eq!(read_serial, serial);
        assert_eq!(frame.width, 8);
        assert_eq!(frame.height, 4);
        assert_eq!(frame.data, expected);
        assert_eq!(reader.slot_state(slot), Some(RingSlotState::Free));
        // Second read with no new frame returns None.
        assert!(reader.read_latest().expect("re-read").is_none());
    }

    let _ = std::fs::remove_file(&path);
}

#[test]
fn frame_ring_display_mode_overwrites_when_consumer_is_slow_or_holding_slot() {
    let path = temp_path("display-mode", "shm");
    let mut writer = FrameRingWriter::create(&path, 4, 4, PixelFormat::Bgra8).expect("create ring");
    let reader = FrameRingReader::open(&path).expect("open ring");

    // Write 10 frames without any consumer reads: producer must never block,
    // and consumer must observe frame 10 as latest.
    for serial in 1u8..=10 {
        let pixels = solid_rgba(4, 4, [serial, 2, 3, 255]);
        let (_, s) = writer.write_frame(&pixels).expect("write");
        assert_eq!(s, u64::from(serial));
    }

    let (latest, latest_serial) = reader
        .read_latest()
        .expect("read latest")
        .expect("latest present");
    assert_eq!(latest_serial, 10);
    assert_eq!(latest.data, solid_rgba(4, 4, [10, 2, 3, 255]));
    assert_eq!(latest.format, PixelFormat::Bgra8);

    // Simulate consumer actively holding slot 0 while producer keeps writing frames.
    let held_slot = 0usize;
    reader
        .with_control(|ctrl| {
            ctrl.slot_states[held_slot].store(RingSlotState::Held as u32, Ordering::Release);
        })
        .expect("hold slot 0");
    for serial in 11u8..=16 {
        let pixels = solid_rgba(4, 4, [serial, 99, 7, 255]);
        let (slot, _) = writer
            .write_frame(&pixels)
            .expect("write while slot 0 held");
        assert_ne!(slot, held_slot, "producer must never overwrite a Held slot");
    }
    // Release held slot and verify latest frame is 16.
    reader
        .with_control(|ctrl| {
            ctrl.slot_states[held_slot].store(RingSlotState::Free as u32, Ordering::Release);
        })
        .expect("release slot 0");
    let (frame16, serial16) = reader
        .read_latest()
        .expect("read after hold")
        .expect("frame 16 present");
    assert_eq!(serial16, 16);
    assert_eq!(frame16.data, solid_rgba(4, 4, [16, 99, 7, 255]));

    let _ = std::fs::remove_file(&path);
}

#[test]
fn frame_ring_rejects_corrupt_header_oversized_dims_truncated_and_symlinks() {
    // 1. Oversized dims rejected by writer
    let bad_dim_path = temp_path("bad-dim", "shm");
    assert!(FrameRingWriter::create(&bad_dim_path, 0, 10, PixelFormat::Rgba8).is_err());
    assert!(
        FrameRingWriter::create(&bad_dim_path, MAX_RING_DIM + 1, 10, PixelFormat::Rgba8).is_err()
    );
    assert!(
        FrameRingWriter::create(&bad_dim_path, 10, MAX_RING_DIM + 1, PixelFormat::Rgba8).is_err()
    );

    // 2. Corrupt magic
    let bad_magic = temp_path("bad-magic", "shm");
    let _w = FrameRingWriter::create(&bad_magic, 4, 4, PixelFormat::Rgba8).expect("create");
    let mut bytes = std::fs::read(&bad_magic).expect("read");
    bytes[0..4].copy_from_slice(b"NOPE");
    std::fs::write(&bad_magic, &bytes).expect("corrupt magic");
    assert!(FrameRingReader::open(&bad_magic).is_err());

    // 3. Corrupt oversized dimensions in header
    let mut bytes = std::fs::read(&bad_magic).expect("read");
    bytes[0..4].copy_from_slice(&RING_MAGIC);
    bytes[8..12].copy_from_slice(&(MAX_RING_DIM + 1).to_ne_bytes());
    std::fs::write(&bad_magic, &bytes).expect("corrupt width");
    assert!(FrameRingReader::open(&bad_magic).is_err());

    // 4. Truncated file
    let trunc = temp_path("trunc", "shm");
    let _w2 = FrameRingWriter::create(&trunc, 8, 8, PixelFormat::Rgba8).expect("create");
    let f = OpenOptions::new().write(true).open(&trunc).expect("open");
    f.set_len(RING_HEADER_BYTES as u64 + 10).expect("truncate");
    assert!(FrameRingReader::open(&trunc).is_err());

    // 5. Symlink rejection on both Reader and Writer
    let real = temp_path("real", "shm");
    let link = temp_path("link", "shm");
    let _w3 = FrameRingWriter::create(&real, 4, 4, PixelFormat::Rgba8).expect("create real");
    symlink(&real, &link).expect("create symlink");
    assert!(
        FrameRingReader::open(&link).is_err(),
        "reader must reject symlink"
    );
    assert!(
        FrameRingWriter::create(&link, 4, 4, PixelFormat::Rgba8).is_err(),
        "writer must reject symlink"
    );

    let _ = std::fs::remove_file(&bad_magic);
    let _ = std::fs::remove_file(&trunc);
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_file(&real);
}

pub(super) struct PrivateTestDir(PathBuf);

impl PrivateTestDir {
    pub(super) fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/gp-fr-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir private test dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        Self(dir)
    }

    pub(super) fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for PrivateTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn surface_port_server_rejects_symlink_regular_file_and_active_socket() {
    let dir = PrivateTestDir::new("sec");
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

    let reg = dir.join("reg-file.txt");
    std::fs::write(&reg, b"keep").expect("write");
    assert!(SurfacePortServer::bind(&reg, Arc::clone(&wake)).is_err());
    assert_eq!(std::fs::read(&reg).expect("still intact"), b"keep");
    assert!(
        !local_sock::lock_file_path(&reg).exists(),
        "rejecting a regular file must not create a lock file"
    );

    let link = dir.join("sock-link.sock");
    symlink(&reg, &link).expect("symlink");
    assert!(SurfacePortServer::bind(&link, Arc::clone(&wake)).is_err());

    let sock = dir.join("active.sock");
    let s1 = SurfacePortServer::bind(&sock, Arc::clone(&wake)).expect("bind s1");
    let mode = std::fs::symlink_metadata(&sock)
        .expect("stat")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert!(
        local_sock::lock_file_path(&sock).exists(),
        "SurfacePortServer must hold <sock>.lock"
    );
    assert!(SurfacePortServer::bind(&sock, Arc::clone(&wake)).is_err());

    drop(s1);
    assert!(!sock.exists(), "socket path must be unlinked on Drop");
}

#[test]
fn surface_port_server_uses_lock_refuses_permissive_parent_and_drops_fast() {
    let dir = PrivateTestDir::new("lockperm");
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

    // Permissive 0750 parent directory must be refused without silently chmodding it.
    let loose = dir.join("loose");
    std::fs::create_dir(&loose).expect("mkdir loose");
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o750)).expect("chmod 0750");
    let loose_sock = loose.join("surface.sock");
    assert!(
        SurfacePortServer::bind(&loose_sock, Arc::clone(&wake)).is_err(),
        "SurfacePortServer must reject 0750 parent directory"
    );
    assert_eq!(
        std::fs::symlink_metadata(&loose)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o750,
        "refused parent directory mode must remain unchanged"
    );

    // Clean bind acquires <sock>.lock and shuts down promptly via self-pipe on Drop.
    let sock = dir.join("clean.sock");
    let srv = SurfacePortServer::bind(&sock, wake).expect("bind clean");
    assert!(local_sock::lock_file_path(&sock).exists());
    let t0 = Instant::now();
    drop(srv);
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "SurfacePortServer::drop must wake poll(2) immediately without sleep"
    );
    assert!(!sock.exists());
}

#[test]
fn surface_port_end_to_end_streaming_configure_input_resize_and_drop() {
    let dir = PrivateTestDir::new("e2e");
    let sock = dir.join("e2e.sock");
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_bg = Arc::clone(&wake_count);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        wake_bg.fetch_add(1, Ordering::SeqCst);
    });

    let server = SurfacePortServer::bind(&sock, wake).expect("bind server");

    let meta = SurfaceMeta {
        title: "Plasma Test".to_owned(),
        app_id: "glyph.test.plasma".to_owned(),
        ..SurfaceMeta::default()
    };
    let mut client =
        SurfacePortClient::connect(&sock, meta.clone(), 8, 6, PixelFormat::Rgba8, true)
            .expect("connect client");
    let initial_ring = client.ring_path().expect("SHM ring path").to_path_buf();
    assert!(initial_ring.exists());

    // 1. Server receives Connected event with matching SurfaceId.
    let ev = server
        .recv_event_timeout(Duration::from_secs(2))
        .expect("Connected event");
    let surface_id = match ev {
        ExternalSurfaceEvent::Connected {
            surface,
            meta: recv_meta,
            ..
        } => {
            assert_eq!(surface, client.surface_id());
            assert_eq!(recv_meta.title, "Plasma Test");
            surface
        }
        other => panic!("expected Connected, got {other:?}"),
    };

    // 2. Producer publishes a frame; server receives matching PixelFrame.
    let px1 = solid_rgba(8, 6, [12, 34, 56, 255]);
    let serial1 = client.publish_frame(&px1, None).expect("publish frame 1");
    assert_eq!(serial1, 1);
    match server
        .recv_event_timeout(Duration::from_secs(2))
        .expect("Frame 1 event")
    {
        ExternalSurfaceEvent::Frame {
            surface,
            frame,
            serial,
            ack_configure,
            ..
        } => {
            assert_eq!(surface, surface_id);
            assert_eq!(serial, 1);
            assert_eq!(ack_configure, None);
            assert_eq!(frame.width, 8);
            assert_eq!(frame.height, 6);
            assert!(frame.premultiplied);
            assert_eq!(frame.data, px1);
        }
        other => panic!("expected Frame 1, got {other:?}"),
    }

    // 3. Server sends Configure + Input to producer.
    let cfg = WindowConfigure {
        serial: ConfigureSerial(42),
        width: 16.0,
        height: 12.0,
        depth: 0.0,
        flags: WindowStateFlags::default(),
    };
    server.send(
        surface_id,
        SurfacePortResponse::Configure {
            configure: cfg,
            scale_factor: Some(2.0),
        },
    );
    server.send(
        surface_id,
        SurfacePortResponse::Input {
            event: SurfaceInput::PointerMotion {
                x: 5.5,
                y: 7.25,
                mods: crate::Modifiers::default(),
            },
        },
    );

    let r1 = client
        .recv_response_timeout(Duration::from_secs(2))
        .expect("Configure response");
    assert_eq!(
        r1,
        SurfacePortResponse::Configure {
            configure: cfg,
            scale_factor: Some(2.0),
        }
    );
    let r2 = client
        .recv_response_timeout(Duration::from_secs(2))
        .expect("Input response");
    assert_eq!(
        r2,
        SurfacePortResponse::Input {
            event: SurfaceInput::PointerMotion {
                x: 5.5,
                y: 7.25,
                mods: crate::Modifiers::default(),
            },
        }
    );

    // 4. Producer resizes ring, updates meta, and publishes acked frame.
    client.resize(16, 12).expect("resize ring");
    let resized_ring = client.ring_path().expect("resized ring path").to_path_buf();
    assert_ne!(resized_ring, initial_ring);
    assert!(resized_ring.exists());

    client
        .update_meta(Some("Plasma Resized".to_owned()), Some(true))
        .expect("update_meta");
    match server
        .recv_event_timeout(Duration::from_secs(2))
        .expect("MetaUpdated event")
    {
        ExternalSurfaceEvent::MetaUpdated {
            surface,
            title,
            urgent,
        } => {
            assert_eq!(surface, surface_id);
            assert_eq!(title.as_deref(), Some("Plasma Resized"));
            assert_eq!(urgent, Some(true));
        }
        other => panic!("expected MetaUpdated, got {other:?}"),
    }

    let px2 = solid_rgba(16, 12, [200, 100, 50, 255]);
    client
        .publish_frame(&px2, Some(42))
        .expect("publish resized frame");
    match server
        .recv_event_timeout(Duration::from_secs(2))
        .expect("Frame 2 event")
    {
        ExternalSurfaceEvent::Frame {
            surface,
            frame,
            ack_configure,
            ..
        } => {
            assert_eq!(surface, surface_id);
            assert_eq!(ack_configure, Some(42));
            assert_eq!(frame.width, 16);
            assert_eq!(frame.height, 12);
            assert_eq!(frame.data, px2);
        }
        other => panic!("expected Frame 2, got {other:?}"),
    }

    // 5. Dropping client sends Bye, removes its SHM ring files, and server emits Disconnected.
    drop(client);
    assert!(
        !initial_ring.exists(),
        "initial ring file must be cleaned up on Drop"
    );
    assert!(
        !resized_ring.exists(),
        "resized ring file must be cleaned up on Drop"
    );

    match server
        .recv_event_timeout(Duration::from_secs(2))
        .expect("Disconnected event")
    {
        ExternalSurfaceEvent::Disconnected { surface } => {
            assert_eq!(surface, surface_id);
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }

    assert!(wake_count.load(Ordering::SeqCst) >= 5);

    drop(server);
    assert!(!sock.exists(), "server socket must be cleaned up on Drop");
}

#[test]
fn surface_port_server_rejects_symlink_ring_in_hello_and_supports_multiple_producers() {
    let dir = PrivateTestDir::new("multi");
    let sock = dir.join("multi-sec.sock");
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let server = SurfacePortServer::bind(&sock, wake).expect("bind server");

    // Malicious client sends a symlink as ring_path in Hello -> server responds with Error.
    let real_ring = temp_path("hello-real", "shm");
    let link_ring = temp_path("hello-link", "shm");
    let _w = FrameRingWriter::create(&real_ring, 4, 4, PixelFormat::Rgba8).expect("create");
    symlink(&real_ring, &link_ring).expect("symlink");

    let mut raw_stream = UnixStream::connect(&sock).expect("connect raw");
    let bad_hello = SurfacePortRequest::Hello {
        protocol_version: PROTOCOL_VERSION,
        meta: SurfaceMeta::default(),
        ring_path: Some(link_ring.to_string_lossy().into_owned()),
        width: 4,
        height: 4,
        format: PixelFormat::Rgba8,
        premultiplied: false,
        client_clipboard_chords: false,
    };
    write_json_line(&mut raw_stream, &bad_hello).expect("send bad hello");
    let mut reader = BufReader::new(raw_stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).expect("read error resp");
    let resp: SurfacePortResponse =
        serde_json::from_str(resp_line.trim()).expect("parse error resp");
    assert!(
        matches!(resp, SurfacePortResponse::Error { .. }),
        "expected Error for symlink ring_path, got {resp:?}"
    );
    drop(reader);

    // Two legitimate concurrent producers get unique SurfaceIds and stream independently.
    let mut c1 = SurfacePortClient::connect(
        &sock,
        SurfaceMeta {
            title: "Producer A".to_owned(),
            ..SurfaceMeta::default()
        },
        4,
        4,
        PixelFormat::Rgba8,
        false,
    )
    .expect("connect c1");
    let mut c2 = SurfacePortClient::connect(
        &sock,
        SurfaceMeta {
            title: "Producer B".to_owned(),
            ..SurfaceMeta::default()
        },
        4,
        4,
        PixelFormat::Rgba8,
        false,
    )
    .expect("connect c2");
    assert_ne!(c1.surface_id(), c2.surface_id());

    let px_a = solid_rgba(4, 4, [1, 2, 3, 255]);
    let px_b = solid_rgba(4, 4, [4, 5, 6, 255]);
    c1.publish_frame(&px_a, None).expect("pub a");
    c2.publish_frame(&px_b, None).expect("pub b");

    let mut seen_connected = 0usize;
    let mut seen_frames = HashMap::new();
    for _ in 0..4 {
        match server
            .recv_event_timeout(Duration::from_secs(2))
            .expect("event")
        {
            ExternalSurfaceEvent::Connected { .. } => seen_connected += 1,
            ExternalSurfaceEvent::Frame { surface, frame, .. } => {
                seen_frames.insert(surface, frame.data);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert_eq!(seen_connected, 2);
    assert_eq!(seen_frames.get(&c1.surface_id()), Some(&px_a));
    assert_eq!(seen_frames.get(&c2.surface_id()), Some(&px_b));

    drop(c1);
    drop(c2);
    drop(server);
    let _ = std::fs::remove_file(&link_ring);
    let _ = std::fs::remove_file(&real_ring);
}

#[test]
fn frame_ring_reader_survives_ftruncate_to_zero_without_sigbus() {
    let path = temp_path("sigbus-trunc", "shm");
    let mut writer = FrameRingWriter::create(&path, 8, 8, PixelFormat::Rgba8).expect("create ring");
    let reader = FrameRingReader::open(&path).expect("open ring");

    let px = solid_rgba(8, 8, [9, 8, 7, 255]);
    writer.write_frame(&px).expect("write initial frame");

    // Hostile producer truncates the ring file to 0 bytes after open().
    let f = OpenOptions::new().write(true).open(&path).expect("open");
    f.set_len(0).expect("truncate to 0");

    let res = reader.read_latest();
    assert!(
        res.is_err(),
        "reading from a truncated ring must return Err instead of SIGBUS, got {res:?}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn frame_ring_writer_refuses_preexisting_file_and_reader_rejects_world_readable() {
    let path = temp_path("preexist", "shm");
    std::fs::write(&path, b"pre-created").expect("pre-create");
    assert!(
        FrameRingWriter::create(&path, 4, 4, PixelFormat::Rgba8).is_err(),
        "O_CREAT|O_EXCL must refuse pre-existing files"
    );
    let _ = std::fs::remove_file(&path);

    let loose = temp_path("loose-mode", "shm");
    let _w = FrameRingWriter::create(&loose, 4, 4, PixelFormat::Rgba8).expect("create");
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    assert!(
        FrameRingReader::open(&loose).is_err(),
        "reader must reject group/world-readable ring files"
    );
    let _ = std::fs::remove_file(&loose);
}

#[test]
fn persistent_line_reader_survives_mid_line_timeouts() {
    use std::io::Read;
    struct ChunkedTimeoutReader {
        chunks: VecDeque<Result<Vec<u8>, ErrorKind>>,
    }
    impl Read for ChunkedTimeoutReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.chunks.pop_front() {
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Some(Err(kind)) => Err(std::io::Error::new(kind, "simulated timeout")),
                None => Ok(0),
            }
        }
    }
    let mut reader = BufReader::new(ChunkedTimeoutReader {
        chunks: VecDeque::from([
            Ok(b"{\"type\":".to_vec()),
            Err(ErrorKind::WouldBlock),
            Ok(b"\"bye\"}\n".to_vec()),
        ]),
    });
    let mut buf = Vec::new();
    assert!(matches!(
        read_line_persistent(&mut reader, &mut buf, MAX_SURFACE_PORT_LINE_BYTES),
        LineRead::Timeout
    ));
    match read_line_persistent(&mut reader, &mut buf, MAX_SURFACE_PORT_LINE_BYTES) {
        LineRead::Line(s) => assert_eq!(s, "{\"type\":\"bye\"}\n"),
        _ => panic!("expected complete line after timeout"),
    }
}
