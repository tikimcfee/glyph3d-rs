//! Producer-side SurfacePort client ([`SurfacePortClient`]) and private SHM ring file
//! lifecycle tracking.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::BufReader;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use glyph_wm::SurfaceId;
use local_sock::{check_socket_parent, current_euid, verify_peer_uid};

use super::protocol::{
    read_line_persistent, validate_gpu_frame, write_json_line, LineRead, SurfacePortRequest,
    SurfacePortResponse, HANDSHAKE_TIMEOUT, MAX_SURFACE_PORT_LINE_BYTES,
};
use super::ring::FrameRingWriter;
use super::shm::{private_runtime_dir, unlink_if_same_inode};
use crate::surface::{PixelFormat, SurfaceMeta, PROTOCOL_VERSION};

fn next_temp_ring_path() -> Result<PathBuf, String> {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let dir = private_runtime_dir()?;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(seq);
    hasher.write_u128(nanos);
    hasher.write_u32(std::process::id());
    let nonce = hasher.finish();
    Ok(dir.join(format!(
        "glyph-ring-{}-{seq}-{nonce:016x}.shm",
        std::process::id()
    )))
}

/// Active SHM ring file and recently retired resize rings owned by [`SurfacePortClient`].
struct ManagedRing {
    writer: FrameRingWriter,
    path: PathBuf,
    inode: (u64, u64),
    retired: Vec<(PathBuf, (u64, u64))>,
}

impl ManagedRing {
    fn create(width: u32, height: u32, format: PixelFormat) -> Result<Self, String> {
        let path = next_temp_ring_path()?;
        let writer = FrameRingWriter::create(&path, width, height, format)?;
        let inode = writer.inode();
        Ok(Self {
            writer,
            path,
            inode,
            retired: Vec::new(),
        })
    }

    fn replace(&mut self, new_writer: FrameRingWriter, new_path: PathBuf, new_inode: (u64, u64)) {
        let old_path = std::mem::replace(&mut self.path, new_path);
        let old_inode = std::mem::replace(&mut self.inode, new_inode);
        self.writer = new_writer;
        self.retired.push((old_path, old_inode));
        // Prune older retired paths while keeping the most recently replaced one alive briefly.
        while self.retired.len() > 2 {
            let (expired_path, expired_inode) = self.retired.remove(0);
            unlink_if_same_inode(&expired_path, expired_inode);
        }
    }

    fn unlink_all(&mut self) {
        unlink_if_same_inode(&self.path, self.inode);
        for (old_path, old_inode) in self.retired.drain(..) {
            unlink_if_same_inode(&old_path, old_inode);
        }
    }
}

/// Producer-side helper that connects to a [`super::SurfacePortServer`], manages its private `0o600`
/// SHM ring file, publishes frames, handles resizes, and polls compositor responses.
pub struct SurfacePortClient {
    surface_id: SurfaceId,
    ring: ManagedRing,
    premultiplied: bool,
    gpu_serial: u64,
    stream: UnixStream,
    responses_rx: mpsc::Receiver<SurfacePortResponse>,
    disconnected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
}

impl SurfacePortClient {
    /// Connect to `socket_path`, create an initial private SHM ring, complete the `Hello` /
    /// `Welcome` handshake, and start a background reader for compositor responses.
    pub fn connect(
        socket_path: impl AsRef<Path>,
        meta: SurfaceMeta,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
    ) -> Result<Self, String> {
        let ring = ManagedRing::create(width, height, format)?;
        let ring_path = ring.path.clone();
        let ring_inode = ring.inode;

        let connect_res = (|| -> Result<Self, String> {
            let euid = current_euid();
            check_socket_parent(socket_path.as_ref(), euid).map_err(|e| {
                format!(
                    "refusing SurfacePort socket {}: {e}",
                    socket_path.as_ref().display()
                )
            })?;
            let mut stream = UnixStream::connect(socket_path.as_ref()).map_err(|e| {
                format!(
                    "failed connecting to SurfacePort socket {}: {e}",
                    socket_path.as_ref().display()
                )
            })?;
            verify_peer_uid(&stream, euid).map_err(|e| {
                format!(
                    "refusing SurfacePort peer {}: {e}",
                    socket_path.as_ref().display()
                )
            })?;
            let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
            let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));

            let hello = SurfacePortRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
                meta,
                ring_path: ring_path.to_string_lossy().into_owned(),
                width,
                height,
                format,
                premultiplied,
            };
            write_json_line(&mut stream, &hello)
                .map_err(|e| format!("failed sending Hello: {e}"))?;

            let read_stream = stream
                .try_clone()
                .map_err(|e| format!("failed cloning client socket: {e}"))?;
            let mut buf_reader = BufReader::new(read_stream);
            let mut line_buf = Vec::new();
            let line = match read_line_persistent(
                &mut buf_reader,
                &mut line_buf,
                MAX_SURFACE_PORT_LINE_BYTES,
            ) {
                LineRead::Line(s) => s,
                LineRead::Eof => {
                    return Err("SurfacePort server closed connection during Hello".to_owned())
                }
                LineRead::TooLong => {
                    return Err("SurfacePort Welcome response exceeded line limit".to_owned())
                }
                LineRead::Timeout => {
                    return Err("timed out waiting for SurfacePort Welcome response".to_owned())
                }
                LineRead::Err(e) => return Err(format!("failed reading Welcome response: {e}")),
            };
            let welcome: SurfacePortResponse = serde_json::from_str(line.trim())
                .map_err(|e| format!("invalid Welcome response JSON: {e}"))?;
            let surface_id = match welcome {
                SurfacePortResponse::Welcome {
                    surface,
                    protocol_version,
                } => {
                    if protocol_version != PROTOCOL_VERSION {
                        return Err(format!(
                            "incompatible server protocol_version {protocol_version}"
                        ));
                    }
                    surface
                }
                SurfacePortResponse::Error { message } => {
                    return Err(format!("SurfacePort server rejected Hello: {message}"));
                }
                other => {
                    return Err(format!(
                        "unexpected response during Hello handshake: {other:?}"
                    ));
                }
            };

            // The reader blocks until a response, EOF, or `Drop`'s `shutdown`.
            let _ = buf_reader.get_ref().set_read_timeout(None);
            let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

            let (responses_tx, responses_rx) = mpsc::channel::<SurfacePortResponse>();
            let shutdown = Arc::new(AtomicBool::new(false));
            let disconnected = Arc::new(AtomicBool::new(false));
            let shutdown_bg = Arc::clone(&shutdown);
            let disconnected_bg = Arc::clone(&disconnected);

            let reader_thread = thread::Builder::new()
                .name("glyph-port-client-reader".to_owned())
                .spawn(move || {
                    let mut resp_buf: Vec<u8> = Vec::new();
                    loop {
                        if shutdown_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let resp_line = match read_line_persistent(
                            &mut buf_reader,
                            &mut resp_buf,
                            MAX_SURFACE_PORT_LINE_BYTES,
                        ) {
                            LineRead::Line(s) => s,
                            LineRead::Eof
                            | LineRead::Timeout
                            | LineRead::TooLong
                            | LineRead::Err(_) => break,
                        };
                        let trimmed = resp_line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_str::<SurfacePortResponse>(trimmed) {
                            if responses_tx.send(msg).is_err() {
                                break;
                            }
                        }
                    }
                    disconnected_bg.store(true, Ordering::Release);
                })
                .map_err(|e| format!("failed spawning SurfacePortClient reader thread: {e}"))?;

            Ok(Self {
                surface_id,
                ring,
                premultiplied,
                gpu_serial: 0,
                stream,
                responses_rx,
                disconnected,
                shutdown,
                reader_thread: Some(reader_thread),
            })
        })();

        if connect_res.is_err() {
            unlink_if_same_inode(&ring_path, ring_inode);
        }
        connect_res
    }

    #[must_use]
    pub fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.ring.writer.width()
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.ring.writer.height()
    }

    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.ring.writer.format()
    }

    #[must_use]
    pub fn ring_path(&self) -> &Path {
        &self.ring.path
    }

    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    /// Write `pixels` into the SHM ring and notify the compositor via `FrameReady`.
    ///
    /// Returns the published monotonic frame serial.
    pub fn publish_frame(
        &mut self,
        pixels: &[u8],
        ack_configure: Option<u64>,
    ) -> Result<u64, String> {
        let (slot, serial) = self.ring.writer.write_frame(pixels)?;
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::FrameReady {
                slot,
                serial,
                ack_configure,
            },
        )
        .map_err(|e| format!("failed sending FrameReady: {e}"))?;
        Ok(serial)
    }

    /// Publish a rendered macOS global `IOSurface` as a zero-copy GPU frame (`GpuFrameReady`).
    /// The producer keeps the surface alive and does not draw into it again until the
    /// compositor has had a frame to sample it (a ring of surfaces, as with SHM slots).
    ///
    /// Returns the GPU frame serial sent (increasing per call).
    pub fn publish_iosurface_frame(
        &mut self,
        iosurface_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        ack_configure: Option<u64>,
    ) -> Result<u64, String> {
        validate_gpu_frame(iosurface_id, width, height)?;
        let serial = self.gpu_serial + 1;
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::GpuFrameReady {
                iosurface_id,
                width,
                height,
                format,
                premultiplied,
                serial,
                ack_configure,
            },
        )
        .map_err(|e| format!("failed sending GpuFrameReady: {e}"))?;
        self.gpu_serial = serial;
        Ok(serial)
    }

    /// Allocate a fresh private SHM ring with dimensions `width x height` and notify the compositor
    /// via `ResizeRing`.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        let new_path = next_temp_ring_path()?;
        let format = self.ring.writer.format();
        let new_writer = FrameRingWriter::create(&new_path, width, height, format)?;
        let new_inode = new_writer.inode();
        if let Err(e) = write_json_line(
            &mut self.stream,
            &SurfacePortRequest::ResizeRing {
                ring_path: new_path.to_string_lossy().into_owned(),
                width,
                height,
                format,
                premultiplied: self.premultiplied,
            },
        ) {
            unlink_if_same_inode(&new_path, new_inode);
            return Err(format!("failed sending ResizeRing: {e}"));
        }

        self.ring.replace(new_writer, new_path, new_inode);
        Ok(())
    }

    /// Update dynamic surface metadata (`title`, `urgent`).
    pub fn update_meta(
        &mut self,
        title: Option<String>,
        urgent: Option<bool>,
    ) -> Result<(), String> {
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::UpdateMeta { title, urgent },
        )
        .map_err(|e| format!("failed sending UpdateMeta: {e}"))
    }

    /// Non-blockingly drain all queued [`SurfacePortResponse`]s from the compositor.
    pub fn poll_responses(&mut self) -> Vec<SurfacePortResponse> {
        let mut out = Vec::new();
        while let Ok(msg) = self.responses_rx.try_recv() {
            out.push(msg);
        }
        out
    }

    /// Wait up to `timeout` for the next [`SurfacePortResponse`].
    pub fn recv_response_timeout(&mut self, timeout: Duration) -> Option<SurfacePortResponse> {
        self.responses_rx.recv_timeout(timeout).ok()
    }
}

impl Drop for SurfacePortClient {
    fn drop(&mut self) {
        let _ = write_json_line(&mut self.stream, &SurfacePortRequest::Bye);
        self.shutdown.store(true, Ordering::Release);
        let _ = self.stream.shutdown(Shutdown::Both);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        self.ring.unlink_all();
    }
}
