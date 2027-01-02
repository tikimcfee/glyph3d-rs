//! Threaded [`RemoteStreamClient`], Unix/TCP transport policy, and writer-loop I/O tests.

use std::io::Read;
use std::net::{Shutdown, SocketAddr, TcpListener};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::{ColorSpace, Modifiers, MouseButton, PixelFormat, SurfaceInput, SurfaceMeta};

use super::client::{writer_loop, SharedStreamState};
use super::tests_support::{connect_ready, sample_batch_raw};
use super::transport::{verify_loopback_addrs, RemoteTransport};
use super::*;

#[test]
fn remote_stream_client_from_unix_stream_and_tcp_end_to_end() {
    // Test from_unix_stream with an in-process UnixStream::pair (simulating data.sock handoff).
    let (client_sock, mut server_sock) = UnixStream::pair().expect("unix pair");
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_bg = Arc::clone(&wakes);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        wakes_bg.fetch_add(1, Ordering::SeqCst);
    });
    let client = RemoteStreamClient::from_unix_stream(
        client_sock,
        "data.sock:node-1/stage.tiles".to_owned(),
        wake,
    )
    .expect("from_unix_stream");
    assert_eq!(
        client.recv_event_timeout(Duration::from_secs(2)),
        Some(RemoteStreamEvent::Connected)
    );

    let full_px = [0xaa, 0xbb, 0xcc, 0xff].repeat(16); // 4x4
    let patch_px = [0x11, 0x22, 0x33, 0xff].repeat(4); // 2x2
    let full_expected = full_px.clone();
    let patch_expected = patch_px.clone();

    let server = thread::spawn(move || {
        server_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        write_packet(
            &mut server_sock,
            &RemotePacket::Hello {
                version: REMOTE_PROTOCOL_VERSION,
                meta: SurfaceMeta {
                    title: "Remote Desktop".to_owned(),
                    app_id: "stage.tiles".to_owned(),
                    ..SurfaceMeta::default()
                },
                inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
                max_dim: MAX_RING_DIM,
            },
        )
        .expect("hello");
        write_packet(
            &mut server_sock,
            &RemotePacket::TileBatch(sample_batch_raw(1, 1, 4, 4, full_px, true)),
        )
        .expect("full batch");
        write_packet(
            &mut server_sock,
            &RemotePacket::TileBatch(TileBatch {
                batch_seq: 2,
                surface_gen: 1,
                layer: 0,
                ack_configure: 9,
                surface_w: 4,
                surface_h: 4,
                scale_fp8: 512,
                format: PixelFormat::Bgra8,
                color_space: ColorSpace::Srgb,
                full_frame: false,
                premultiplied: true,
                rects: vec![TileRect {
                    x: 2,
                    y: 2,
                    w: 2,
                    h: 2,
                    codec: FrameEncoding::Deflate,
                    solid_fill: false,
                    payload: encode_deflate(&patch_px).expect("deflate"),
                }],
            }),
        )
        .expect("patch batch");

        let mut received = Vec::new();
        while let Ok(pkt) = read_packet(&mut server_sock) {
            let done = matches!(pkt, RemotePacket::Close);
            received.push(pkt);
            if done {
                break;
            }
        }
        received
    });

    match client
        .recv_event_timeout(Duration::from_secs(2))
        .expect("Hello")
    {
        RemoteStreamEvent::Hello {
            version,
            meta,
            inflight_window,
            ..
        } => {
            assert_eq!(version, REMOTE_PROTOCOL_VERSION);
            assert_eq!(meta.title, "Remote Desktop");
            assert_eq!(inflight_window, DEFAULT_INFLIGHT_WINDOW_DESKTOP);
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    match client
        .recv_event_timeout(Duration::from_secs(2))
        .expect("batch 1")
    {
        RemoteStreamEvent::Batch(b) => {
            assert_eq!(b.batch_seq, 1);
            assert!(b.full_frame);
            assert_eq!(b.rects[0].data, full_expected);
        }
        other => panic!("expected Batch 1, got {other:?}"),
    }
    match client
        .recv_event_timeout(Duration::from_secs(2))
        .expect("batch 2")
    {
        RemoteStreamEvent::Batch(b) => {
            assert_eq!(b.batch_seq, 2);
            assert!(!b.full_frame);
            assert_eq!(b.ack_configure, Some(9));
            assert_eq!(b.scale_fp8, 512);
            assert_eq!(b.rects[0].data, patch_expected);
        }
        other => panic!("expected Batch 2, got {other:?}"),
    }

    assert!(client.send_batch_ack(2, None));
    assert!(client.send_configure(9, 800, 600, 512));
    assert!(client.send_visibility(false));
    assert!(client.send_set_pace(60));
    assert!(client.send_input(SurfaceInput::PointerButton {
        button: MouseButton::Left,
        pressed: true,
        x: 10.0,
        y: 20.0,
        mods: Modifiers::default(),
    }));
    assert!(client.send_close());

    let got = server.join().expect("server");
    assert!(got.contains(&RemotePacket::BatchAck {
        last_batch_seq: 2,
        window: None,
    }));
    assert!(got.contains(&RemotePacket::Configure {
        serial: 9,
        width: 800,
        height: 600,
        scale_fp8: 512
    }));
    assert!(got.contains(&RemotePacket::Visibility { visible: false }));
    assert!(got.contains(&RemotePacket::SetPace { hz: 60 }));
    assert!(got.contains(&RemotePacket::Close));
    assert!(wakes.load(Ordering::SeqCst) >= 3);
    drop(client);
}

#[test]
fn remote_stream_client_unix_socket_roundtrip() {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let sock = PathBuf::from(format!(
        "/tmp/glyph-port-remote-unix-{}-{}.sock",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).expect("bind unix");

    let server_thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept unix");
        let px = [1, 2, 3, 255].repeat(4); // 2x2
        write_packet(
            &mut stream,
            &RemotePacket::TileBatch(TileBatch {
                batch_seq: 7,
                surface_gen: 1,
                layer: 0,
                ack_configure: 0,
                surface_w: 2,
                surface_h: 2,
                scale_fp8: 256,
                format: PixelFormat::Xrgb8,
                color_space: ColorSpace::Srgb,
                full_frame: true,
                premultiplied: false,
                rects: vec![TileRect {
                    x: 0,
                    y: 0,
                    w: 2,
                    h: 2,
                    codec: FrameEncoding::Rle4,
                    solid_fill: false,
                    payload: encode_rle4(&px),
                }],
            }),
        )
        .expect("write batch");
        write_packet(&mut stream, &RemotePacket::Close).expect("write close");
    });

    let addr = format!("unix:{}", sock.display());
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let client = connect_ready(&addr, wake);

    match client
        .recv_event_timeout(Duration::from_secs(2))
        .expect("batch")
    {
        RemoteStreamEvent::Batch(batch) => {
            assert_eq!(batch.batch_seq, 7);
            assert_eq!(batch.width, 2);
            assert_eq!(batch.height, 2);
            assert_eq!(batch.format, PixelFormat::Xrgb8);
            assert_eq!(batch.rects[0].data, [1, 2, 3, 255].repeat(4));
        }
        other => panic!("expected Batch, got {other:?}"),
    }
    assert_eq!(
        client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("closed"),
        RemoteStreamEvent::Closed { reason: None }
    );

    drop(client);
    server_thread.join().expect("server join");
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn remote_stream_client_drop_does_not_deadlock_while_peer_stays_open() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr").to_string();

    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server_thread = thread::spawn(move || {
        let (_stream, _) = listener.accept().expect("accept");
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let client = connect_ready(&addr, wake);
    let t0 = Instant::now();
    drop(client);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "RemoteStreamClient::drop must return promptly even when peer stays open"
    );
    let _ = done_tx.send(());
    server_thread.join().expect("join server");
}

#[test]
fn tcp_remote_addr_enforces_loopback_only_policy_and_preserves_unix() {
    for ok_addr in [
        "127.0.0.1:9000",
        "127.0.0.2:9000",
        "[::1]:9000",
        "::1:9000",
        "localhost:9000",
        "LOCALHOST:9000",
        "unix:/tmp/remote.sock",
        "/tmp/remote.sock",
        "./remote.sock",
    ] {
        assert!(
            validate_remote_addr(ok_addr).is_ok(),
            "expected {ok_addr:?} to be accepted"
        );
    }

    for bad_addr in [
        "203.0.113.5:9000",
        "example.com:9000",
        "0.0.0.0:9000",
        "[::]:9000",
        "[fe80::1]:9000",
        "localhost.example.com:9000",
    ] {
        let err = validate_remote_addr(bad_addr)
            .expect_err(&format!("expected {bad_addr:?} to be rejected"));
        assert!(
            err.contains("loopback"),
            "rejection for {bad_addr:?} should mention loopback policy: {err:?}"
        );
    }

    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let conn_err = match RemoteStreamClient::connect_background("203.0.113.5:9000", wake) {
        Ok(_) => panic!("non-loopback connect must fail"),
        Err(err) => err,
    };
    assert!(conn_err.contains("loopback"), "got {conn_err:?}");

    let loop_sa = SocketAddr::from(([127, 0, 0, 1], 9000));
    let lan_sa = SocketAddr::from(([203, 0, 113, 5], 9000));
    assert_eq!(
        verify_loopback_addrs("localhost:9000", [loop_sa]).unwrap(),
        vec![loop_sa]
    );
    let mixed_err = verify_loopback_addrs("localhost:9000", [loop_sa, lan_sa])
        .expect_err("mixed loopback + non-loopback resolution must fail");
    assert!(mixed_err.contains("loopback"), "got {mixed_err:?}");
}

/// `B2` regression test: pasting > 64 KiB (70 KiB) MUST drop & log the oversized control
/// packet without killing `writer_loop` or freezing the stream, while a genuine fatal writer
/// I/O error MUST emit `RemoteStreamEvent::Closed` and wake the host.
#[test]
fn oversized_control_paste_keeps_stream_alive_and_real_writer_eof_emits_closed() {
    let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
    server_sock
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let client = RemoteStreamClient::from_unix_stream(
        client_sock,
        "b2-test".to_owned(),
        Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .expect("client");
    assert_eq!(
        client.recv_event_timeout(Duration::from_secs(2)),
        Some(RemoteStreamEvent::Connected)
    );

    // Send a 70 KiB Paste (exceeds MAX_REMOTE_JSON_BYTES = 64 KiB) followed by valid packets.
    assert!(client.send_input(SurfaceInput::Paste("x".repeat(70 * 1024))));
    assert!(client.send_batch_ack(5, None));
    assert!(client.send_visibility(true));

    let pkt1 = read_packet(&mut server_sock).expect("BatchAck after 70 KiB paste");
    let pkt2 = read_packet(&mut server_sock).expect("Visibility after 70 KiB paste");
    assert_eq!(
        pkt1,
        RemotePacket::BatchAck {
            last_batch_seq: 5,
            window: None,
        }
    );
    assert_eq!(pkt2, RemotePacket::Visibility { visible: true });
    assert!(
        !client.is_closed(),
        "70 KiB paste must NOT mark RemoteStreamClient closed"
    );

    // Real fatal writer failure: drop server socket and write -> client MUST emit Closed + wake!
    let wakes_before_drop = wakes.load(Ordering::SeqCst);
    drop(server_sock);
    let _ = client.send_visibility(false);
    let closed_ev = client
        .recv_event_timeout(Duration::from_secs(3))
        .expect("Closed event on fatal writer/peer disconnect");
    assert!(
        matches!(closed_ev, RemoteStreamEvent::Closed { .. }),
        "expected Closed event, got {closed_ev:?}"
    );
    assert!(client.is_closed());
    assert!(
        wakes.load(Ordering::SeqCst) > wakes_before_drop,
        "Closed event must wake host"
    );
}

/// Promise: once `shutdown` is set to `true`, `writer_loop` exits immediately without
/// transmitting a queued outbound packet onto the transport.
#[test]
fn writer_loop_exits_without_transmitting_queued_packet_after_shutdown() {
    let (client_sock, mut server_sock) = UnixStream::pair().expect("unix socketpair");
    let mut transport = RemoteTransport::Unix(client_sock);
    let shared = SharedStreamState::new(Arc::new(|| {}));
    shared.shutdown.store(true, Ordering::Release);

    assert!(shared
        .outbound
        .push(RemotePacket::Visibility { visible: true }));
    // Close outbound so even a broken writer that ignores `shutdown` terminates after popping
    // the queued packet instead of blocking forever on a second `pop()`.
    shared.outbound.close();

    writer_loop(&mut transport, &shared);
    // Drop the writer side so `server_sock` reaches EOF immediately after any leaked bytes.
    drop(transport);
    server_sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set_read_timeout");
    let mut received = Vec::new();
    server_sock
        .read_to_end(&mut received)
        .expect("read server_sock to EOF");
    assert!(
        received.is_empty(),
        "writer_loop must not transmit queued packets after shutdown is set (sent {} bytes)",
        received.len()
    );
}

/// Promise: a real OS write error in `writer_loop` (with the peer's write half kept open so
/// `reader_loop` stays blocked) deterministically emits `RemoteStreamEvent::Closed { reason: Some(_) }`
/// originating from `writer_loop`, wakes the host, closes outbound, and marks `client.is_closed()`.
#[test]
fn writer_loop_real_unix_write_error_emits_closed_and_marks_client_closed() {
    let (client_sock, server_sock) = UnixStream::pair().expect("unix socketpair");
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let client = RemoteStreamClient::from_unix_stream(
        client_sock,
        "writer-epipe-test".to_owned(),
        Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .expect("from_unix_stream");
    assert_eq!(
        client.recv_event_timeout(Duration::from_secs(2)),
        Some(RemoteStreamEvent::Connected)
    );

    // Half-close ONLY the peer's read end while keeping `server_sock` alive so `reader_loop`
    // cannot see EOF; writing from `writer_loop` hits real OS `EPIPE` immediately.
    server_sock
        .shutdown(Shutdown::Read)
        .expect("shutdown server read half");
    let wakes_before = wakes.load(Ordering::SeqCst);
    assert!(client.send_visibility(false));

    match client
        .recv_event_timeout(Duration::from_secs(3))
        .expect("Closed event from writer_loop")
    {
        RemoteStreamEvent::Closed {
            reason: Some(reason),
        } => {
            assert!(
                reason.contains("failed writing"),
                "expected Closed reason from writer_loop write error, got: {reason}"
            );
        }
        other => panic!("expected Closed with write error reason, got {other:?}"),
    }
    assert!(client.is_closed());
    assert!(!client.send_visibility(true));
    assert!(wakes.load(Ordering::SeqCst) > wakes_before);

    drop(server_sock);
    drop(client);
}

/// Promise: when the peer is already closed or read-shutdown at connect time (including with
/// queued outbound packets ready for `writer_loop`), `RemoteStreamClient` always emits
/// `Connected` strictly before `Closed` on both `from_unix_stream` and background openers.
#[test]
fn remote_stream_client_always_emits_connected_before_closed_on_immediate_peer_drop() {
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

    // 1. Direct `from_unix_stream` with an already-dropped peer socket.
    for iter in 0..16 {
        let (client_sock, server_sock) = UnixStream::pair().expect("pair");
        drop(server_sock);
        let client = RemoteStreamClient::from_unix_stream(
            client_sock,
            format!("immediate-drop-{iter}"),
            Arc::clone(&wake),
        )
        .expect("from_unix_stream");
        let _ = client.send_visibility(false);

        let first = client
            .recv_event_timeout(Duration::from_secs(3))
            .expect("first event");
        let second = client
            .recv_event_timeout(Duration::from_secs(3))
            .expect("second event");
        assert_eq!(
            first,
            RemoteStreamEvent::Connected,
            "iter {iter}: Connected must precede Closed (got {first:?}, then {second:?})"
        );
        assert!(
            matches!(second, RemoteStreamEvent::Closed { .. }),
            "iter {iter}: expected Closed after Connected, got {second:?}"
        );
        assert!(client.is_closed());
        drop(client);
    }

    // 2. Background opener (`connect_background_inner`) with an outbound packet already
    // queued BEFORE connect completes and a peer socket that immediately fails writes/reads.
    for iter in 0..16 {
        let (client_sock, server_sock) = UnixStream::pair().expect("pair");
        let keep_server = if iter % 2 == 0 {
            server_sock
                .shutdown(Shutdown::Read)
                .expect("shutdown server read");
            Some(server_sock)
        } else {
            drop(server_sock);
            None
        };
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let client = RemoteStreamClient::from_unix_opener_background(
            format!("bg-immediate-drop-{iter}"),
            Arc::clone(&wake),
            move || {
                go_rx.recv().map_err(|e| format!("gate canceled: {e}"))?;
                Ok(client_sock)
            },
        )
        .expect("from_unix_opener_background");
        // Queue a packet BEFORE the opener returns so `writer_thread` immediately hits EPIPE
        // the moment it starts.
        assert!(client.send_visibility(false));
        go_tx.send(()).expect("release opener");

        let first = client
            .recv_event_timeout(Duration::from_secs(3))
            .expect("first bg event");
        let second = client
            .recv_event_timeout(Duration::from_secs(3))
            .expect("second bg event");
        assert_eq!(
            first,
            RemoteStreamEvent::Connected,
            "bg iter {iter}: Connected must precede Closed (got {first:?}, then {second:?})"
        );
        assert!(
            matches!(second, RemoteStreamEvent::Closed { .. }),
            "bg iter {iter}: expected Closed after Connected, got {second:?}"
        );
        assert!(client.is_closed());
        drop(keep_server);
        drop(client);
    }
}
