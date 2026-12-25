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
    };
    let line = serde_json::to_string(&req).expect("encode");
    assert!(line.contains("\"type\":\"gpu_frame_ready\""), "{line}");
    let back: SurfacePortRequest = serde_json::from_str(&line).expect("decode");
    assert_eq!(back, req);
}

#[test]
fn event_queue_coalesces_cpu_and_gpu_frames_latest_wins() {
    let mut q = SurfaceEventQueue::default();
    q.push(cpu_frame(1, 1, Some(3)));
    q.push(gpu_frame(1, 50, 1, None));
    q.push(ExternalSurfaceEvent::MetaUpdated {
        surface: SurfaceId(1),
        title: Some("t".to_owned()),
        urgent: None,
    });
    q.push(gpu_frame(1, 51, 2, None));
    q.push(gpu_frame(2, 70, 1, Some(8)));
    let out = q.drain();
    assert_eq!(out.len(), 3, "{out:?}");
    assert!(matches!(out[0], ExternalSurfaceEvent::MetaUpdated { .. }));
    match &out[1] {
        ExternalSurfaceEvent::GpuFrame {
            surface,
            handle: GpuSurfaceHandle::IoSurface { iosurface_id, .. },
            serial,
            ack_configure,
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

    // A CPU frame supersedes a pending GPU frame, and Disconnected drops both kinds.
    q.push(gpu_frame(3, 90, 1, None));
    q.push(cpu_frame(3, 4, None));
    let out = q.drain();
    assert!(
        matches!(out[..], [ExternalSurfaceEvent::Frame { serial: 4, .. }]),
        "{out:?}"
    );
    q.push(gpu_frame(4, 91, 1, None));
    q.push(ExternalSurfaceEvent::Disconnected {
        surface: SurfaceId(4),
    });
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
            ring_path: ring.to_string_lossy().into_owned(),
            width: 4,
            height: 4,
            format: PixelFormat::Bgra8,
            premultiplied: true,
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
    };
    send(&mut raw, &gpu(0, 8, 1, None));
    assert!(matches!(next_response(), SurfacePortResponse::Error { .. }));
    send(&mut raw, &gpu(7, MAX_RING_DIM + 1, 1, None));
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
