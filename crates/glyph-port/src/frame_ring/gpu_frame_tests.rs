//! Tests for zero-copy GPU (`IOSurface`) frame requests, coalescing, and server validation.

use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use glyph_wm::SurfaceId;

use super::protocol::{write_json_line, SurfaceEventQueue};
use super::*;
use crate::gpu_handle::GpuSurfaceHandle;
use crate::pane::{CursorImage, CursorShape, OverlayPlacement, PaneCursor, MAX_OVERLAYS_PER_PANE};
use crate::surface::{PixelFormat, PixelFrame, SurfaceMeta, PROTOCOL_VERSION};

struct PrivateGpuDir(PathBuf);

impl PrivateGpuDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/gp-gpu-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir private gpu dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        Self(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for PrivateGpuDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn gpu_frame(surface: u64, id: u32, serial: u64, ack: Option<u64>) -> ExternalSurfaceEvent {
    ExternalSurfaceEvent::GpuFrame {
        surface: SurfaceId(surface),
        handle: GpuSurfaceHandle::IoSurface {
            iosurface_id: id,
            width: 32,
            height: 16,
            format: PixelFormat::Bgra8,
            premultiplied: true,
        },
        serial,
        ack_configure: ack,
        scale_factor: None,
        src_crop: None,
        overlay: None,
    }
}

fn cpu_frame(surface: u64, serial: u64, ack: Option<u64>) -> ExternalSurfaceEvent {
    ExternalSurfaceEvent::Frame {
        surface: SurfaceId(surface),
        frame: PixelFrame {
            width: 2,
            height: 2,
            stride: 8,
            format: PixelFormat::Rgba8,
            premultiplied: false,
            data: vec![0; 16],
        },
        serial,
        ack_configure: ack,
        scale_factor: None,
    }
}

#[test]
fn gpu_frame_ready_wire_round_trip() {
    let req = SurfacePortRequest::GpuFrameReady {
        iosurface_id: 0x1234,
        width: 1280,
        height: 720,
        format: PixelFormat::Xrgb8,
        premultiplied: false,
        serial: 9,
        ack_configure: Some(4),
        scale_factor: Some(2.0),
        src_crop: None,
        overlay: None,
    };
    let line = serde_json::to_string(&req).expect("encode");
    assert!(line.contains("\"type\":\"gpu_frame_ready\""), "{line}");
    let back: SurfacePortRequest = serde_json::from_str(&line).expect("decode");
    assert_eq!(back, req);

    // Legacy wire JSON without `scale_factor` or `ring_path` must still decode cleanly.
    let legacy_gpu = r#"{"type":"gpu_frame_ready","iosurface_id":7,"width":64,"height":32,"format":"bgra8","premultiplied":true,"serial":1,"ack_configure":null}"#;
    let parsed_gpu: SurfacePortRequest = serde_json::from_str(legacy_gpu).expect("legacy gpu");
    assert!(matches!(
        parsed_gpu,
        SurfacePortRequest::GpuFrameReady {
            scale_factor: None,
            ..
        }
    ));

    let released = SurfacePortResponse::GpuFrameReleased {
        iosurface_id: 7,
        serial: 3,
    };
    let rel_json = serde_json::to_string(&released).expect("encode release");
    assert_eq!(
        serde_json::from_str::<SurfacePortResponse>(&rel_json).expect("decode release"),
        released
    );
    let vis = SurfacePortResponse::Visibility { visible: false };
    let vis_json = serde_json::to_string(&vis).expect("encode vis");
    assert_eq!(
        serde_json::from_str::<SurfacePortResponse>(&vis_json).expect("decode vis"),
        vis
    );
}

#[test]
fn event_queue_coalesces_cpu_and_gpu_frames_latest_wins() {
    let mut q = SurfaceEventQueue::default();
    assert_eq!(q.push(cpu_frame(1, 1, Some(3))), None);
    assert_eq!(q.push(gpu_frame(1, 50, 1, None)), None);
    assert_eq!(
        q.push(ExternalSurfaceEvent::MetaUpdated {
            surface: SurfaceId(1),
            title: Some("t".to_owned()),
            urgent: None,
        }),
        None
    );
    // Coalescing GPU frame 50 -> 51 returns (surface 1, iosurface 50, serial 1) for immediate release.
    assert_eq!(
        q.push(gpu_frame(1, 51, 2, None)),
        Some((SurfaceId(1), 50, 1))
    );
    assert_eq!(q.push(gpu_frame(2, 70, 1, Some(8))), None);
    let out = q.drain();
    assert_eq!(out.len(), 3, "{out:?}");
    assert!(matches!(out[0], ExternalSurfaceEvent::MetaUpdated { .. }));
    match &out[1] {
        ExternalSurfaceEvent::GpuFrame {
            surface,
            handle: GpuSurfaceHandle::IoSurface { iosurface_id, .. },
            serial,
            ack_configure,
            ..
        } => {
            assert_eq!(*surface, SurfaceId(1));
            assert_eq!(*iosurface_id, 51, "latest GPU frame wins");
            assert_eq!(*serial, 2);
            assert_eq!(
                *ack_configure,
                Some(3),
                "the CPU frame's ack carries forward"
            );
        }
        other => panic!("expected surface 1 GpuFrame, got {other:?}"),
    }
    assert!(matches!(
        out[2],
        ExternalSurfaceEvent::GpuFrame {
            surface: SurfaceId(2),
            ack_configure: Some(8),
            ..
        }
    ));

    // A CPU frame supersedes a pending GPU frame (returning it for release), and Disconnected drops both.
    assert_eq!(q.push(gpu_frame(3, 90, 1, None)), None);
    assert_eq!(q.push(cpu_frame(3, 4, None)), Some((SurfaceId(3), 90, 1)));
    let out = q.drain();
    assert!(
        matches!(out[..], [ExternalSurfaceEvent::Frame { serial: 4, .. }]),
        "{out:?}"
    );
    assert_eq!(q.push(gpu_frame(4, 91, 1, None)), None);
    assert_eq!(
        q.push(ExternalSurfaceEvent::Disconnected {
            surface: SurfaceId(4),
        }),
        None
    );
    let out = q.drain();
    assert!(
        matches!(out[..], [ExternalSurfaceEvent::Disconnected { .. }]),
        "{out:?}"
    );
}

/// Client → server → `ExternalSurfaceEvent::GpuFrame`, with frames coalesced while the
/// host is not draining. Waits on the server's wake callback, never on a clock.
#[test]
fn surface_port_gpu_frames_reach_the_host_coalesced() {
    let dir = PrivateGpuDir::new("e2e");
    let sock = dir.join("e2e.sock");
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let wake_tx = Mutex::new(wake_tx);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = wake_tx.lock().map(|tx| tx.send(()));
    });
    let server = SurfacePortServer::bind(&sock, wake).expect("bind");
    let mut client = SurfacePortClient::connect(
        &sock,
        SurfaceMeta::default(),
        4,
        4,
        PixelFormat::Bgra8,
        true,
    )
    .expect("connect");
    let wait = Duration::from_secs(5);
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::Connected { .. })
    ));
    wake_rx.recv_timeout(wait).expect("Connected wake");

    // Local validation refuses before anything is sent.
    assert!(client
        .publish_iosurface_frame(0, 8, 8, PixelFormat::Bgra8, true, None)
        .is_err());
    assert!(client
        .publish_iosurface_frame(5, 0, 8, PixelFormat::Bgra8, true, None)
        .is_err());

    for (id, ack) in [(11, Some(2)), (12, None), (13, None)] {
        client
            .publish_iosurface_frame(id, 640, 480, PixelFormat::Rgba8, false, ack)
            .expect("publish");
    }
    client
        .update_meta(Some("barrier".to_owned()), None)
        .expect("meta barrier");
    // Three frames and the meta update are queued once four wakes have fired.
    for _ in 0..4 {
        wake_rx.recv_timeout(wait).expect("wake");
    }
    let out = server.drain_events();
    assert_eq!(out.len(), 2, "{out:?}");
    match &out[0] {
        ExternalSurfaceEvent::GpuFrame {
            surface,
            handle:
                GpuSurfaceHandle::IoSurface {
                    iosurface_id,
                    width,
                    height,
                    format,
                    premultiplied,
                },
            serial,
            ack_configure,
            ..
        } => {
            assert_eq!(*surface, client.surface_id());
            assert_eq!(
                (*iosurface_id, *width, *height, *format, *premultiplied),
                (13, 640, 480, PixelFormat::Rgba8, false)
            );
            assert_eq!(*serial, 3);
            assert_eq!(*ack_configure, Some(2));
        }
        other => panic!("expected GpuFrame, got {other:?}"),
    }
    assert!(matches!(out[1], ExternalSurfaceEvent::MetaUpdated { .. }));

    // The two coalesced frames (id 11/serial 1 and id 12/serial 2) must be released back to the
    // producer so its IOSurface pool never leaks.
    let rel1 = client
        .recv_response_timeout(wait)
        .expect("release for coalesced frame 1");
    let rel2 = client
        .recv_response_timeout(wait)
        .expect("release for coalesced frame 2");
    assert_eq!(
        (rel1, rel2),
        (
            SurfacePortResponse::GpuFrameReleased {
                iosurface_id: 11,
                serial: 1,
            },
            SurfacePortResponse::GpuFrameReleased {
                iosurface_id: 12,
                serial: 2,
            },
        )
    );
}

#[test]
fn gpu_only_handshake_omits_shm_ring_and_can_upgrade_to_shm_on_resize() {
    let dir = PrivateGpuDir::new("gpu-only");
    let sock = dir.join("gpu-only.sock");
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let wake_tx = Mutex::new(wake_tx);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = wake_tx.lock().map(|tx| tx.send(()));
    });
    let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind");
    let mut client = SurfacePortClient::connect_gpu_only_with_wake(
        &sock,
        SurfaceMeta {
            title: "GPU-Only App".to_owned(),
            app_id: "test.gpu-only".to_owned(),
            ..SurfaceMeta::default()
        },
        320,
        240,
        PixelFormat::Bgra8,
        true,
        wake,
    )
    .expect("connect gpu-only");
    assert!(
        client.ring_path().is_none(),
        "GPU-only must allocate zero SHM files"
    );
    assert_eq!((client.width(), client.height()), (320, 240));
    let wait = Duration::from_secs(5);
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::Connected { .. })
    ));

    // GPU frames carry explicit scale_factor cleanly.
    let s1 = client
        .publish_iosurface_frame_scaled(77, 640, 480, PixelFormat::Bgra8, true, Some(5), Some(2.0))
        .expect("publish scaled gpu frame");
    assert_eq!(s1, 1);
    match server.recv_event_timeout(wait) {
        Some(ExternalSurfaceEvent::GpuFrame {
            handle:
                GpuSurfaceHandle::IoSurface {
                    iosurface_id: 77,
                    width: 640,
                    height: 480,
                    ..
                },
            serial: 1,
            ack_configure: Some(5),
            scale_factor: Some(sf),
            ..
        }) => assert!((sf - 2.0).abs() < 1e-4),
        other => panic!("expected scaled GpuFrame, got {other:?}"),
    }

    // Wake callback fires when server sends Visibility + GpuFrameReleased.
    server.send(
        client.surface_id(),
        SurfacePortResponse::Visibility { visible: false },
    );
    wake_rx
        .recv_timeout(wait)
        .expect("client wake for Visibility");
    assert_eq!(
        client.recv_response_timeout(wait),
        Some(SurfacePortResponse::Visibility { visible: false })
    );

    // Upgrading GPU-only client into SHM fallback via resize_with_format works cleanly.
    client
        .resize_with_format(16, 12, PixelFormat::Rgba8, true)
        .expect("upgrade to SHM");
    let shm_path = client
        .ring_path()
        .expect("ring path after resize")
        .to_path_buf();
    assert!(shm_path.exists());
    let px = vec![42u8; 16 * 12 * 4];
    let s_cpu = client
        .publish_frame_scaled(&px, Some(6), Some(1.5))
        .expect("publish SHM fallback frame");
    assert_eq!(s_cpu, 1);
    match server.recv_event_timeout(wait) {
        Some(ExternalSurfaceEvent::Frame {
            frame,
            ack_configure: Some(6),
            scale_factor: Some(sf),
            ..
        }) => {
            assert_eq!((frame.width, frame.height, frame.data), (16, 12, px));
            assert!((sf - 1.5).abs() < 1e-4);
        }
        other => panic!("expected SHM Frame after fallback, got {other:?}"),
    }

    drop(client);
    assert!(!shm_path.exists(), "fallback SHM ring cleaned up on drop");
}

/// The server refuses an id-0 / oversized GPU frame and folds a stale serial's ack into
/// the next delivered frame.
#[test]
fn surface_port_server_validates_gpu_frames_and_carries_stale_acks() {
    let dir = PrivateGpuDir::new("raw");
    let sock = dir.join("raw.sock");
    let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind");
    let ring = dir.join("raw-ring.shm");
    let _w = FrameRingWriter::create(&ring, 4, 4, PixelFormat::Bgra8).expect("ring");
    let mut raw = UnixStream::connect(&sock).expect("connect");
    let send = |raw: &mut UnixStream, req: &SurfacePortRequest| {
        write_json_line(raw, req).expect("send");
    };
    send(
        &mut raw,
        &SurfacePortRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
            meta: SurfaceMeta::default(),
            ring_path: Some(ring.to_string_lossy().into_owned()),
            width: 4,
            height: 4,
            format: PixelFormat::Bgra8,
            premultiplied: true,
            client_clipboard_chords: false,
        },
    );
    let mut reader = BufReader::new(raw.try_clone().expect("clone"));
    let mut next_response = || {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read response");
        serde_json::from_str::<SurfacePortResponse>(line.trim()).expect("parse response")
    };
    assert!(matches!(
        next_response(),
        SurfacePortResponse::Welcome { .. }
    ));
    let wait = Duration::from_secs(5);
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::Connected { .. })
    ));
    let gpu = |id: u32, w: u32, serial: u64, ack: Option<u64>| SurfacePortRequest::GpuFrameReady {
        iosurface_id: id,
        width: w,
        height: 8,
        format: PixelFormat::Bgra8,
        premultiplied: true,
        serial,
        ack_configure: ack,
        scale_factor: None,
        src_crop: None,
        overlay: None,
    };
    send(&mut raw, &gpu(0, 8, 1, None));
    assert!(matches!(next_response(), SurfacePortResponse::Error { .. }));
    send(&mut raw, &gpu(7, MAX_RING_DIM + 1, 1, None));
    assert_eq!(
        next_response(),
        SurfacePortResponse::GpuFrameReleased {
            iosurface_id: 7,
            serial: 1,
        }
    );
    assert!(matches!(next_response(), SurfacePortResponse::Error { .. }));

    send(&mut raw, &gpu(7, 8, 5, None));
    match server.recv_event_timeout(wait) {
        Some(ExternalSurfaceEvent::GpuFrame { serial: 5, .. }) => {}
        other => panic!("expected GpuFrame 5, got {other:?}"),
    }
    send(&mut raw, &gpu(8, 8, 3, Some(9))); // stale: dropped, ack carried
    send(&mut raw, &gpu(9, 8, 6, None));
    match server.recv_event_timeout(wait) {
        Some(ExternalSurfaceEvent::GpuFrame {
            serial: 6,
            ack_configure: Some(9),
            handle: GpuSurfaceHandle::IoSurface {
                iosurface_id: 9, ..
            },
            ..
        }) => {}
        other => panic!("expected GpuFrame 6 carrying ack 9, got {other:?}"),
    }
    raw.shutdown(Shutdown::Both).expect("shutdown raw producer");
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::Disconnected { .. })
    ));
    let _ = std::fs::remove_file(&ring);
}

#[test]
fn surface_port_wave2_signals_and_fullscreen_roundtrip() {
    let dir = PrivateGpuDir::new("wave2-signals");
    let sock = dir.join("surface.sock");
    let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind server");
    let mut client = SurfacePortClient::connect_with_options(
        &sock,
        SurfaceMeta::default(),
        16,
        16,
        PixelFormat::Bgra8,
        true,
        SurfacePortConnectOptions {
            create_shm_ring: false,
            client_clipboard_chords: true,
            wake: None,
        },
    )
    .expect("connect wave2 client");

    let wait = Duration::from_secs(5);
    let sid = match server.recv_event_timeout(wait) {
        Some(ExternalSurfaceEvent::Connected {
            surface,
            client_clipboard_chords,
            ..
        }) => {
            assert!(client_clipboard_chords);
            surface
        }
        other => panic!("expected Connected, got {other:?}"),
    };

    // Named, hidden, and inline custom image cursors roundtrip cleanly; oversized rejected.
    client
        .set_cursor(PaneCursor::Shape {
            shape: CursorShape::Pointer,
        })
        .expect("set shape cursor");
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::CursorChanged {
            cursor: PaneCursor::Shape {
                shape: CursorShape::Pointer
            },
            ..
        })
    ));

    let img = CursorImage {
        width: 2,
        height: 2,
        hotspot: (1, 0),
        rgba: vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 128,
        ],
    };
    client
        .set_cursor(PaneCursor::Image(img.clone()))
        .expect("set image cursor");
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::CursorChanged {
            cursor: PaneCursor::Image(got),
            ..
        }) if got == img
    ));

    let too_big = CursorImage {
        width: 65,
        height: 65,
        hotspot: (0, 0),
        rgba: vec![0; 65 * 65 * 4],
    };
    assert!(client.set_cursor(PaneCursor::Image(too_big)).is_err());

    // Clipboard + primary + IME area + SetFullscreen.
    client
        .set_clipboard("copied-text", false)
        .expect("set clipboard");
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::ClipboardSet {
            text,
            primary: false,
            ..
        }) if text == "copied-text"
    ));
    client
        .set_clipboard("primary-sel", true)
        .expect("set primary");
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::ClipboardSet {
            text,
            primary: true,
            ..
        }) if text == "primary-sel"
    ));

    client
        .set_ime_area([12.5, 44.0, 2.0, 18.0])
        .expect("set ime area");
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::ImeAreaSet { rect, .. })
            if rect == [12.5, 44.0, 2.0, 18.0]
    ));
    assert!(client.set_ime_area([f32::NAN, 0.0, 1.0, 1.0]).is_err());

    client.set_fullscreen(true).expect("set fullscreen true");
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::FullscreenRequested {
            fullscreen: true,
            ..
        })
    ));

    // Compositor -> producer FramePresented & DismissOverlays responses.
    server.send(
        sid,
        SurfacePortResponse::FramePresented {
            serial: 42,
            refresh_hz: 120,
        },
    );
    server.send(sid, SurfacePortResponse::DismissOverlays);
    assert_eq!(
        client.recv_response_timeout(wait),
        Some(SurfacePortResponse::FramePresented {
            serial: 42,
            refresh_hz: 120,
        })
    );
    assert_eq!(
        client.recv_response_timeout(wait),
        Some(SurfacePortResponse::DismissOverlays)
    );
}

#[test]
fn surface_port_overlays_coalesce_per_layer_validate_crop_and_release_gpu_on_remove() {
    let dir = PrivateGpuDir::new("wave2-overlays");
    let sock = dir.join("surface.sock");
    let server = SurfacePortServer::bind(&sock, Arc::new(|| {})).expect("bind server");
    let mut client = SurfacePortClient::connect_gpu_only(
        &sock,
        SurfaceMeta::default(),
        64,
        64,
        PixelFormat::Bgra8,
        true,
    )
    .expect("connect");

    let wait = Duration::from_secs(5);
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::Connected { .. })
    ));

    // Publishing to an unregistered overlay releases the iosurface_id and returns Error.
    let bad_s = client
        .publish_iosurface_frame_ext(
            999,
            16,
            16,
            PixelFormat::Bgra8,
            true,
            None,
            Some(1.0),
            None,
            Some(7),
        )
        .expect("send unregistered overlay frame");
    assert_eq!(
        client.recv_response_timeout(wait),
        Some(SurfacePortResponse::GpuFrameReleased {
            iosurface_id: 999,
            serial: bad_s,
        })
    );
    assert!(matches!(
        client.recv_response_timeout(wait),
        Some(SurfacePortResponse::Error { .. })
    ));

    // Register overlay 1 and publish main + two overlay frames before draining:
    // main and overlay coalesce independently, and overlay #1 is released on overwrite.
    let ov1 = OverlayPlacement {
        id: 1,
        rect: [10, 20, 120, 80],
        z: 100,
        clipped: false,
        grab: true,
    };
    client.upsert_overlay(ov1).expect("upsert overlay 1");
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::OverlayUpserted { overlay, .. }) if overlay == ov1
    ));

    let s_main = client
        .publish_iosurface_frame_ext(
            101,
            64,
            64,
            PixelFormat::Bgra8,
            true,
            Some(5),
            Some(2.0),
            Some([0, 0, 32, 32]),
            None,
        )
        .expect("main gpu frame");
    let s_ov_a = client
        .publish_iosurface_frame_ext(
            201,
            32,
            32,
            PixelFormat::Bgra8,
            true,
            Some(99),
            Some(2.0),
            Some([4, 4, 16, 16]),
            Some(1),
        )
        .expect("ov frame a");
    let s_ov_b = client
        .publish_iosurface_frame_ext(
            202,
            32,
            32,
            PixelFormat::Bgra8,
            true,
            None,
            Some(2.0),
            None,
            Some(1),
        )
        .expect("ov frame b");

    // Superseded overlay frame 201 must release immediately while main frame 101 stays queued!
    assert_eq!(
        client.recv_response_timeout(wait),
        Some(SurfacePortResponse::GpuFrameReleased {
            iosurface_id: 201,
            serial: s_ov_a,
        })
    );

    // Removing overlay 1 before draining must ALSO release undrained overlay frame 202!
    client.remove_overlay(1).expect("remove overlay 1");
    assert_eq!(
        client.recv_response_timeout(wait),
        Some(SurfacePortResponse::GpuFrameReleased {
            iosurface_id: 202,
            serial: s_ov_b,
        })
    );

    // Draining now delivers the intact main frame (with src_crop + ack_configure=5) and OverlayRemoved.
    match server.recv_event_timeout(wait) {
        Some(ExternalSurfaceEvent::GpuFrame {
            handle:
                GpuSurfaceHandle::IoSurface {
                    iosurface_id: 101, ..
                },
            serial,
            ack_configure: Some(5),
            src_crop: Some([0, 0, 32, 32]),
            overlay: None,
            ..
        }) => assert_eq!(serial, s_main),
        other => panic!("expected intact main GpuFrame 101, got {other:?}"),
    }
    assert!(matches!(
        server.recv_event_timeout(wait),
        Some(ExternalSurfaceEvent::OverlayRemoved { id: 1, .. })
    ));

    // Enforce MAX_OVERLAYS_PER_PANE cap.
    for id in 1..=(MAX_OVERLAYS_PER_PANE as u32) {
        client
            .upsert_overlay(OverlayPlacement {
                id,
                rect: [0, 0, 10, 10],
                z: id as i32,
                clipped: false,
                grab: false,
            })
            .expect("upsert within cap");
    }
    client
        .upsert_overlay(OverlayPlacement {
            id: (MAX_OVERLAYS_PER_PANE as u32) + 1,
            rect: [0, 0, 10, 10],
            z: 99,
            clipped: false,
            grab: false,
        })
        .expect("send over cap");
    assert!(matches!(
        client.recv_response_timeout(wait),
        Some(SurfacePortResponse::Error { .. })
    ));
}
