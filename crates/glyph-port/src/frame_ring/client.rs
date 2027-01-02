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
    read_line_persistent, sanitize_scale_factor, validate_gpu_frame, validate_surface_dims,
    write_json_line, LineRead, SurfacePortRequest, SurfacePortResponse, HANDSHAKE_TIMEOUT,
    MAX_SURFACE_PORT_LINE_BYTES,
};
use super::ring::FrameRingWriter;
use super::shm::{private_runtime_dir, unlink_if_same_inode, MAX_RING_DIM};
use crate::pane::{truncate_utf8_bytes, OverlayPlacement, PaneCursor, MAX_INLINE_CLIPBOARD_BYTES};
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

/// Optional connection flags for [`SurfacePortClient::connect_with_options`].
#[derive(Default)]
pub struct SurfacePortConnectOptions {
    /// Allocate a private SHM ring file on connect (`false` for GPU-only `IOSurface` producers).
    pub create_shm_ring: bool,
    /// When `true`, Stage forwards raw paste chords (`Cmd+V`/`Ctrl+V`) instead of intercepting
    /// them into `SurfaceInput::Paste` (enables rich DOM/image paste for same-host browsers).
    pub client_clipboard_chords: bool,
    /// Optional wake callback invoked from the reader thread on any response or disconnect.
    pub wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Producer-side helper that connects to a [`super::SurfacePortServer`], manages an optional
/// private `0o600` SHM ring file, publishes SHM or zero-copy GPU frames, handles resizes, and
/// receives compositor responses.
pub struct SurfacePortClient {
    surface_id: SurfaceId,
    ring: Option<ManagedRing>,
    width: u32,
    height: u32,
    format: PixelFormat,
    premultiplied: bool,
    gpu_serial: u64,
    stream: UnixStream,
    responses_rx: mpsc::Receiver<SurfacePortResponse>,
    disconnected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
}

impl SurfacePortClient {
    /// Connect to `socket_path` with explicit [`SurfacePortConnectOptions`].
    pub fn connect_with_options(
        socket_path: impl AsRef<Path>,
        meta: SurfaceMeta,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        options: SurfacePortConnectOptions,
    ) -> Result<Self, String> {
        Self::connect_inner(
            socket_path.as_ref(),
            meta,
            width,
            height,
            format,
            premultiplied,
            options.create_shm_ring,
            options.client_clipboard_chords,
            options.wake,
        )
    }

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
        Self::connect_inner(
            socket_path.as_ref(),
            meta,
            width,
            height,
            format,
            premultiplied,
            true,
            false,
            None,
        )
    }

    /// Like [`Self::connect`], invoking `wake` from the reader thread whenever a compositor
    /// response arrives or the connection closes (enabling strict 0 Hz event-driven loops).
    pub fn connect_with_wake(
        socket_path: impl AsRef<Path>,
        meta: SurfaceMeta,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::connect_inner(
            socket_path.as_ref(),
            meta,
            width,
            height,
            format,
            premultiplied,
            true,
            false,
            Some(wake),
        )
    }

    /// Connect in GPU-only mode (`ring_path: None`, allocating zero SHM ring files on disk) for
    /// zero-copy `GpuFrameReady` producers (e.g. macOS Metal `IOSurface`). Calling
    /// [`Self::resize`] later still creates an SHM ring transparently for clean fallback.
    pub fn connect_gpu_only(
        socket_path: impl AsRef<Path>,
        meta: SurfaceMeta,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
    ) -> Result<Self, String> {
        Self::connect_inner(
            socket_path.as_ref(),
            meta,
            width,
            height,
            format,
            premultiplied,
            false,
            false,
            None,
        )
    }

    /// Like [`Self::connect_gpu_only`], invoking `wake` whenever a compositor response arrives or
    /// the connection closes.
    pub fn connect_gpu_only_with_wake(
        socket_path: impl AsRef<Path>,
        meta: SurfaceMeta,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::connect_inner(
            socket_path.as_ref(),
            meta,
            width,
            height,
            format,
            premultiplied,
            false,
            false,
            Some(wake),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared internal connect helper factoring SHM vs GPU-only handshake and optional wake hook"
    )]
    fn connect_inner(
        socket_path: &Path,
        meta: SurfaceMeta,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        create_shm_ring: bool,
        client_clipboard_chords: bool,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        validate_surface_dims("SurfacePortClient::connect", width, height)?;
        let ring = if create_shm_ring {
            Some(ManagedRing::create(width, height, format)?)
        } else {
            None
        };
        let cleanup_ring = ring.as_ref().map(|r| (r.path.clone(), r.inode));
        let ring_path = ring.as_ref().map(|r| r.path.to_string_lossy().into_owned());

        let connect_res = (|| -> Result<Self, String> {
            let euid = current_euid();
            check_socket_parent(socket_path, euid).map_err(|e| {
                format!("refusing SurfacePort socket {}: {e}", socket_path.display())
            })?;
            let mut stream = UnixStream::connect(socket_path).map_err(|e| {
                format!(
                    "failed connecting to SurfacePort socket {}: {e}",
                    socket_path.display()
                )
            })?;
            verify_peer_uid(&stream, euid)
                .map_err(|e| format!("refusing SurfacePort peer {}: {e}", socket_path.display()))?;
            let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
            let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));

            let hello = SurfacePortRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
                meta,
                ring_path,
                width,
                height,
                format,
                premultiplied,
                client_clipboard_chords,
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
                            if let Some(ref w) = wake {
                                w();
                            }
                        }
                    }
                    disconnected_bg.store(true, Ordering::Release);
                    if let Some(ref w) = wake {
                        w();
                    }
                })
                .map_err(|e| format!("failed spawning SurfacePortClient reader thread: {e}"))?;

            Ok(Self {
                surface_id,
                ring,
                width,
                height,
                format,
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
            if let Some((path, inode)) = cleanup_ring {
                unlink_if_same_inode(&path, inode);
            }
        }
        connect_res
    }

    #[must_use]
    pub fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.ring.as_ref().map_or(self.width, |r| r.writer.width())
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.ring
            .as_ref()
            .map_or(self.height, |r| r.writer.height())
    }

    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.ring
            .as_ref()
            .map_or(self.format, |r| r.writer.format())
    }

    /// Active SHM ring file path, or `None` when connected in GPU-only mode (`connect_gpu_only`).
    #[must_use]
    pub fn ring_path(&self) -> Option<&Path> {
        self.ring.as_ref().map(|r| r.path.as_path())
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
        self.publish_frame_scaled(pixels, ack_configure, None)
    }

    /// Write `pixels` into the SHM ring and notify the compositor via `FrameReady`, tagging the
    /// frame with its backing `scale_factor` (e.g. `Some(2.0)` for HiDPI/Retina).
    pub fn publish_frame_scaled(
        &mut self,
        pixels: &[u8],
        ack_configure: Option<u64>,
        scale_factor: Option<f32>,
    ) -> Result<u64, String> {
        let ring = self.ring.as_mut().ok_or_else(|| {
            "SurfacePortClient has no open SHM ring; call resize() first".to_owned()
        })?;
        let (slot, serial) = ring.writer.write_frame(pixels)?;
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::FrameReady {
                slot,
                serial,
                ack_configure,
                scale_factor: sanitize_scale_factor(scale_factor),
            },
        )
        .map_err(|e| format!("failed sending FrameReady: {e}"))?;
        Ok(serial)
    }

    /// Publish a rendered macOS global `IOSurface` as a zero-copy GPU frame (`GpuFrameReady`).
    /// The producer keeps the surface alive and does not draw into it again until the
    /// compositor returns [`SurfacePortResponse::GpuFrameReleased`] for `(iosurface_id, serial)`.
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
        self.publish_iosurface_frame_scaled(
            iosurface_id,
            width,
            height,
            format,
            premultiplied,
            ack_configure,
            None,
        )
    }

    /// Publish a rendered macOS global `IOSurface` as a zero-copy GPU frame (`GpuFrameReady`),
    /// tagging the frame with its backing `scale_factor` (e.g. `Some(2.0)` for Retina).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors GpuFrameReady wire fields with explicit backing scale factor"
    )]
    pub fn publish_iosurface_frame_scaled(
        &mut self,
        iosurface_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        ack_configure: Option<u64>,
        scale_factor: Option<f32>,
    ) -> Result<u64, String> {
        self.publish_iosurface_frame_ext(
            iosurface_id,
            width,
            height,
            format,
            premultiplied,
            ack_configure,
            scale_factor,
            None,
            None,
        )
    }

    /// Publish a rendered macOS global `IOSurface` as a zero-copy GPU frame (`GpuFrameReady`),
    /// with optional `scale_factor`, buffer-pixel `src_crop`, and target `overlay` ID (`None` =
    /// main pane, `Some(id)` = overlay registered via [`Self::upsert_overlay`]).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors full GpuFrameReady wire fields cleanly for zero-copy producers"
    )]
    pub fn publish_iosurface_frame_ext(
        &mut self,
        iosurface_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        ack_configure: Option<u64>,
        scale_factor: Option<f32>,
        src_crop: Option<[u32; 4]>,
        overlay: Option<u32>,
    ) -> Result<u64, String> {
        validate_gpu_frame(iosurface_id, width, height, src_crop, overlay)?;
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
                ack_configure: if overlay.is_none() {
                    ack_configure
                } else {
                    None
                },
                scale_factor: sanitize_scale_factor(scale_factor),
                src_crop,
                overlay,
            },
        )
        .map_err(|e| format!("failed sending GpuFrameReady: {e}"))?;
        self.gpu_serial = serial;
        if overlay.is_none() {
            self.width = width;
            self.height = height;
        }
        Ok(serial)
    }

    /// Allocate a fresh private SHM ring with dimensions `width x height` and notify the compositor
    /// via `ResizeRing` (also upgrades a GPU-only client into SHM mode on demand).
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        let format = self.format();
        self.resize_with_format(width, height, format, self.premultiplied)
    }

    /// Allocate a fresh private SHM ring with explicit `(width, height, format, premultiplied)`
    /// and notify the compositor via `ResizeRing`.
    pub fn resize_with_format(
        &mut self,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
    ) -> Result<(), String> {
        let new_path = next_temp_ring_path()?;
        let new_writer = FrameRingWriter::create(&new_path, width, height, format)?;
        let new_inode = new_writer.inode();
        if let Err(e) = write_json_line(
            &mut self.stream,
            &SurfacePortRequest::ResizeRing {
                ring_path: new_path.to_string_lossy().into_owned(),
                width,
                height,
                format,
                premultiplied,
            },
        ) {
            unlink_if_same_inode(&new_path, new_inode);
            return Err(format!("failed sending ResizeRing: {e}"));
        }

        self.width = width;
        self.height = height;
        self.format = format;
        self.premultiplied = premultiplied;
        match self.ring.as_mut() {
            Some(ring) => ring.replace(new_writer, new_path, new_inode),
            None => {
                self.ring = Some(ManagedRing {
                    writer: new_writer,
                    path: new_path,
                    inode: new_inode,
                    retired: Vec::new(),
                });
            }
        }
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

    /// Update the pointer cursor displayed while hovering this pane.
    pub fn set_cursor(&mut self, cursor: PaneCursor) -> Result<(), String> {
        cursor.validate_wire()?;
        write_json_line(&mut self.stream, &SurfacePortRequest::SetCursor { cursor })
            .map_err(|e| format!("failed sending SetCursor: {e}"))
    }

    /// Write UTF-8 text to the host clipboard (`primary = false`) or Linux `PRIMARY` selection
    /// (`primary = true`). Truncates cleanly along UTF-8 char boundaries at
    /// [`MAX_INLINE_CLIPBOARD_BYTES`]; ignores empty strings.
    pub fn set_clipboard(&mut self, text: &str, primary: bool) -> Result<(), String> {
        let clamped = truncate_utf8_bytes(text, MAX_INLINE_CLIPBOARD_BYTES);
        if clamped.is_empty() {
            return Ok(());
        }
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::SetClipboard {
                text: clamped.to_owned(),
                primary,
            },
        )
        .map_err(|e| format!("failed sending SetClipboard: {e}"))
    }

    /// Report the caret rectangle `[x, y, width, height]` in pane content-local logical pixels
    /// for OS IME candidate popup positioning.
    pub fn set_ime_area(&mut self, rect: [f32; 4]) -> Result<(), String> {
        if !rect.iter().all(|v| v.is_finite()) || rect[2] < 0.0 || rect[3] < 0.0 {
            return Err(format!("invalid SetImeArea rect {rect:?}"));
        }
        write_json_line(&mut self.stream, &SurfacePortRequest::SetImeArea { rect })
            .map_err(|e| format!("failed sending SetImeArea: {e}"))
    }

    /// Register or reposition a child overlay (`id != 0`) anchored to this pane.
    pub fn upsert_overlay(&mut self, overlay: OverlayPlacement) -> Result<(), String> {
        overlay.validate(MAX_RING_DIM)?;
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::UpsertOverlay { overlay },
        )
        .map_err(|e| format!("failed sending UpsertOverlay: {e}"))
    }

    /// Remove a child overlay (`id != 0`) anchored to this pane.
    pub fn remove_overlay(&mut self, id: u32) -> Result<(), String> {
        if id == 0 {
            return Err("RemoveOverlay id 0 is reserved for the main pane".to_owned());
        }
        write_json_line(&mut self.stream, &SurfacePortRequest::RemoveOverlay { id })
            .map_err(|e| format!("failed sending RemoveOverlay: {e}"))
    }

    /// Ask Stage to enter (`true`) or exit (`false`) fullscreen for this pane.
    pub fn set_fullscreen(&mut self, fullscreen: bool) -> Result<(), String> {
        write_json_line(
            &mut self.stream,
            &SurfacePortRequest::SetFullscreen { fullscreen },
        )
        .map_err(|e| format!("failed sending SetFullscreen: {e}"))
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
        if let Some(mut ring) = self.ring.take() {
            ring.unlink_all();
        }
    }
}
