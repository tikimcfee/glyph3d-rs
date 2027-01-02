//! Compositor-side SurfacePort Unix-socket listener ([`SurfacePortServer`]) and per-producer
//! session state machine.

use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::net::Shutdown;
use std::ops::ControlFlow;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use glyph_wm::SurfaceId;
use local_sock::{
    current_euid, run_accept_loop, AcceptConfig, AcceptHandler, AcceptLoopHandle, BindOptions,
    BoundSocket, ClientSlotGuard,
};

use super::protocol::{
    read_line_persistent, sanitize_scale_factor, validate_gpu_frame, validate_surface_dims,
    write_json_line, ClientOutbox, ExternalSurfaceEvent, LineRead, SurfaceEventQueue,
    SurfacePortRequest, SurfacePortResponse, DEFAULT_SURFACE_ID_START, HANDSHAKE_TIMEOUT,
    MAX_CONCURRENT_PRODUCERS, MAX_SURFACE_PORT_LINE_BYTES,
};
use super::ring::FrameRingReader;
use super::shm::{MAX_RING_DIM, RING_SLOTS};
use crate::gpu_handle::GpuSurfaceHandle;
use crate::pane::{
    OverlayPlacement, PaneCursor, MAX_INLINE_CLIPBOARD_BYTES, MAX_OVERLAYS_PER_PANE,
};
use crate::surface::{PixelFormat, SurfaceMeta, PROTOCOL_VERSION};

/// Every accepted producer stream, keyed by connection, so [`SurfacePortServer`]'s `Drop` can
/// shut each one down and so wake its reader, which blocks without a timeout. `None` once the
/// server is shutting down: a stream accepted after that is shut down at once.
type ProducerStreams = Arc<Mutex<Option<HashMap<u64, UnixStream>>>>;

/// Removes one connection from [`ProducerStreams`] when its producer thread ends.
struct ProducerRegistration {
    streams: ProducerStreams,
    conn: u64,
}

impl Drop for ProducerRegistration {
    fn drop(&mut self) {
        let mut guard = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(map) = guard.as_mut() {
            map.remove(&self.conn);
        }
    }
}

/// Shared state across [`SurfacePortServer`], its accept loop, and active producer threads.
struct ServerShared {
    shutdown: Arc<AtomicBool>,
    next_surface_id: AtomicU64,
    events: (Mutex<SurfaceEventQueue>, Condvar),
    clients: Mutex<HashMap<SurfaceId, Arc<ClientOutbox>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl ServerShared {
    fn push_event(&self, ev: ExternalSurfaceEvent) {
        let released = {
            let mut q = self
                .events
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.push(ev)
        };
        if let Some((surface, iosurface_id, serial)) = released {
            let outbox = self
                .clients
                .lock()
                .ok()
                .and_then(|map| map.get(&surface).cloned());
            if let Some(outbox) = outbox {
                outbox.push(SurfacePortResponse::GpuFrameReleased {
                    iosurface_id,
                    serial,
                });
            }
        }
        (self.wake)();
        self.events.1.notify_one();
    }
}

/// Unix-socket + SHM ring listener hosted by `glyph-host` (`--stage-surface-socket`).
pub struct SurfacePortServer {
    accept_handle: AcceptLoopHandle,
    shared: Arc<ServerShared>,
    streams: ProducerStreams,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept_thread: Option<JoinHandle<()>>,
    /// Dropped last (after `Drop` joins `accept_thread` and `client_threads`): unlinks the
    /// socket iff `(dev, ino)` still matches and releases `<socket>.lock` afterwards.
    bound: BoundSocket,
}

impl SurfacePortServer {
    /// Bind the SurfacePort Unix socket at `socket_path` with `0o600` permissions.
    ///
    /// Allocates unique [`SurfaceId`]s starting from `1_000_000`.
    pub fn bind(
        socket_path: impl AsRef<Path>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::bind_with_id_start(socket_path, DEFAULT_SURFACE_ID_START, wake)
    }

    /// Bind the SurfacePort Unix socket at `socket_path`, allocating [`SurfaceId`]s starting
    /// at `first_surface_id`.
    pub fn bind_with_id_start(
        socket_path: impl AsRef<Path>,
        first_surface_id: u64,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let mut bound = BoundSocket::bind_private(socket_path.as_ref(), BindOptions::default())
            .map_err(|e| format!("failed binding SurfacePort socket: {e}"))?;
        let listener = bound
            .take_listener()
            .ok_or_else(|| "bound SurfacePort socket missing listener".to_owned())?;
        let (accept_handle, accept_state) = AcceptLoopHandle::pair()
            .map_err(|e| format!("failed creating SurfacePort accept pipes: {e}"))?;
        let shutdown = accept_handle.shutdown_flag();

        let shared = Arc::new(ServerShared {
            shutdown,
            next_surface_id: AtomicU64::new(first_surface_id),
            events: (Mutex::new(SurfaceEventQueue::default()), Condvar::new()),
            clients: Mutex::new(HashMap::new()),
            wake,
        });
        let client_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let streams: ProducerStreams = Arc::new(Mutex::new(Some(HashMap::new())));

        let shared_bg = Arc::clone(&shared);
        let threads_bg = Arc::clone(&client_threads);
        let streams_bg = Arc::clone(&streams);
        let accept_thread = thread::Builder::new()
            .name("glyph-port-surface-accept".to_owned())
            .spawn(move || {
                let mut handler = SurfaceAcceptHandler {
                    shared: shared_bg,
                    client_threads: threads_bg,
                    streams: streams_bg,
                    next_conn: 0,
                };
                run_accept_loop(
                    listener,
                    accept_state,
                    AcceptConfig {
                        expected_uid: current_euid(),
                        max_clients: Some(MAX_CONCURRENT_PRODUCERS),
                        nonblocking_streams: false,
                    },
                    &mut handler,
                );
            })
            .map_err(|e| format!("failed spawning SurfacePort accept thread: {e}"))?;

        Ok(Self {
            accept_handle,
            shared,
            streams,
            client_threads,
            accept_thread: Some(accept_thread),
            bound,
        })
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        self.bound.path()
    }

    /// Non-blockingly drain all pending external surface events (coalesced latest frame per surface).
    pub fn drain_events(&self) -> Vec<ExternalSurfaceEvent> {
        self.accept_handle.rearm_if_paused();
        let mut q = self
            .shared
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.drain()
    }

    /// Wait up to `timeout` for the next [`ExternalSurfaceEvent`] (useful in dedicated loops and tests).
    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<ExternalSurfaceEvent> {
        self.accept_handle.rearm_if_paused();
        let deadline = Instant::now() + timeout;
        let mut q = self
            .shared
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(ev) = q.pop_front() {
                return Some(ev);
            }
            let rem = deadline.checked_duration_since(Instant::now())?;
            let (guard, wait_res) = self
                .shared
                .events
                .1
                .wait_timeout(q, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q = guard;
            if wait_res.timed_out() {
                return q.pop_front();
            }
        }
    }

    /// Send a compositor message back to one connected external producer.
    ///
    /// Uses a priority-aware bounded queue so `Input` floods never evict `Configure` or `CloseRequested`.
    pub fn send(&self, surface: SurfaceId, msg: SurfacePortResponse) {
        let outbox = self
            .shared
            .clients
            .lock()
            .ok()
            .and_then(|map| map.get(&surface).cloned());
        if let Some(outbox) = outbox {
            outbox.push(msg);
        }
    }

    /// Forcefully close one producer connection (e.g. after `CloseRequested` or failed window registration).
    pub fn disconnect(&self, surface: SurfaceId) {
        let outbox = self
            .shared
            .clients
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&surface));
        if let Some(outbox) = outbox {
            outbox.close();
        }
    }
}

impl Drop for SurfacePortServer {
    fn drop(&mut self) {
        self.accept_handle.signal_shutdown();
        let streams = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        for stream in streams.into_iter().flat_map(HashMap::into_values) {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let handles: Vec<JoinHandle<()>> = self
            .client_threads
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default();
        for h in handles {
            let _ = h.join();
        }
    }
}

struct SurfaceAcceptHandler {
    shared: Arc<ServerShared>,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    streams: ProducerStreams,
    next_conn: u64,
}

impl AcceptHandler for SurfaceAcceptHandler {
    fn on_accept(&mut self, stream: UnixStream, slot: ClientSlotGuard) {
        // On macOS/BSD, accepted streams can inherit O_NONBLOCK from the non-blocking listener.
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
        let Ok(registered) = stream.try_clone() else {
            return;
        };
        let conn = self.next_conn;
        self.next_conn += 1;
        let accepted = {
            let mut guard = self
                .streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .as_mut()
                .map(|map| map.insert(conn, registered))
                .is_some()
        };
        if !accepted {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let registration = ProducerRegistration {
            streams: Arc::clone(&self.streams),
            conn,
        };
        let shared_c = Arc::clone(&self.shared);
        if let Ok(handle) = thread::Builder::new()
            .name("glyph-port-surface-client".to_owned())
            .spawn(move || {
                let _slot = slot;
                let _registration = registration;
                handle_producer(stream, shared_c);
            })
        {
            if let Ok(mut handles) = self.client_threads.lock() {
                handles.push(handle);
            }
        }
    }

    fn on_overflow(&mut self, mut stream: UnixStream) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
        let _ = write_json_line(
            &mut stream,
            &SurfacePortResponse::Error {
                message: "too many concurrent SurfacePort producers".to_owned(),
            },
        );
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn on_reject(&mut self, mut stream: UnixStream, _err: std::io::Error) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
        let _ = write_json_line(
            &mut stream,
            &SurfacePortResponse::Error {
                message: "SurfacePort peer UID mismatch".to_owned(),
            },
        );
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn on_reap(&mut self) {
        if let Ok(mut handles) = self.client_threads.lock() {
            let mut i = 0;
            while i < handles.len() {
                if handles[i].is_finished() {
                    let h = handles.swap_remove(i);
                    let _ = h.join();
                } else {
                    i += 1;
                }
            }
        }
    }
}

fn open_validated_ring(
    ring_path: &str,
    width: u32,
    height: u32,
    format: PixelFormat,
) -> Result<FrameRingReader, String> {
    let reader = FrameRingReader::open(ring_path)?;
    if reader.width() != width || reader.height() != height || reader.format() != format {
        return Err(format!(
            "ring header mismatch: file is {}x{} {:?}, request declared {}x{} {:?}",
            reader.width(),
            reader.height(),
            reader.format(),
            width,
            height,
            format
        ));
    }
    Ok(reader)
}

struct HelloArgs {
    protocol_version: u32,
    meta: SurfaceMeta,
    ring_path: Option<String>,
    width: u32,
    height: u32,
    format: PixelFormat,
    premultiplied: bool,
    client_clipboard_chords: bool,
}

struct GpuFrameArgs {
    iosurface_id: u32,
    width: u32,
    height: u32,
    format: PixelFormat,
    premultiplied: bool,
    serial: u64,
    ack_configure: Option<u64>,
    scale_factor: Option<f32>,
    src_crop: Option<[u32; 4]>,
    overlay: Option<u32>,
}

/// Per-connection server-side protocol state for one connected external producer.
#[derive(Default)]
struct ProducerSession {
    surface_id: Option<SurfaceId>,
    ring_reader: Option<FrameRingReader>,
    premultiplied: bool,
    last_delivered_serial: u64,
    carried_ack: Option<u64>,
    last_gpu_serial: u64,
    overlays: HashSet<u32>,
}

impl ProducerSession {
    fn handle_request(
        &mut self,
        req: SurfacePortRequest,
        stream: &UnixStream,
        shared: &ServerShared,
        outbox: &Arc<ClientOutbox>,
    ) -> ControlFlow<()> {
        match req {
            SurfacePortRequest::Hello {
                protocol_version,
                meta,
                ring_path,
                width,
                height,
                format,
                premultiplied,
                client_clipboard_chords,
            } => self.on_hello(
                HelloArgs {
                    protocol_version,
                    meta,
                    ring_path,
                    width,
                    height,
                    format,
                    premultiplied,
                    client_clipboard_chords,
                },
                stream,
                shared,
                outbox,
            ),
            SurfacePortRequest::ResizeRing {
                ring_path,
                width,
                height,
                format,
                premultiplied,
            } => {
                self.on_resize_ring(&ring_path, width, height, format, premultiplied, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::FrameReady {
                slot,
                serial,
                ack_configure,
                scale_factor,
            } => {
                self.on_frame_ready(slot, serial, ack_configure, scale_factor, shared, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::GpuFrameReady {
                iosurface_id,
                width,
                height,
                format,
                premultiplied,
                serial,
                ack_configure,
                scale_factor,
                src_crop,
                overlay,
            } => {
                self.on_gpu_frame_ready(
                    GpuFrameArgs {
                        iosurface_id,
                        width,
                        height,
                        format,
                        premultiplied,
                        serial,
                        ack_configure,
                        scale_factor,
                        src_crop,
                        overlay,
                    },
                    shared,
                    outbox,
                );
                ControlFlow::Continue(())
            }
            SurfacePortRequest::UpdateMeta { title, urgent } => {
                self.on_update_meta(title, urgent, shared, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::SetCursor { cursor } => {
                self.on_set_cursor(cursor, shared, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::SetClipboard { text, primary } => {
                self.on_set_clipboard(text, primary, shared, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::SetImeArea { rect } => {
                self.on_set_ime_area(rect, shared, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::UpsertOverlay { overlay } => {
                self.on_upsert_overlay(overlay, shared, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::RemoveOverlay { id } => {
                self.on_remove_overlay(id, shared, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::SetFullscreen { fullscreen } => {
                self.on_set_fullscreen(fullscreen, shared, outbox);
                ControlFlow::Continue(())
            }
            SurfacePortRequest::Bye => ControlFlow::Break(()),
        }
    }

    fn on_hello(
        &mut self,
        args: HelloArgs,
        stream: &UnixStream,
        shared: &ServerShared,
        outbox: &Arc<ClientOutbox>,
    ) -> ControlFlow<()> {
        if self.surface_id.is_some() {
            outbox.push(SurfacePortResponse::Error {
                message: "producer already completed Hello handshake".to_owned(),
            });
            return ControlFlow::Continue(());
        }
        if args.protocol_version != PROTOCOL_VERSION {
            outbox.push(SurfacePortResponse::Error {
                message: format!(
                    "unsupported SurfacePort protocol_version {} (expected {PROTOCOL_VERSION})",
                    args.protocol_version
                ),
            });
            return ControlFlow::Break(());
        }
        let opened_ring = match args.ring_path.as_deref() {
            Some(path) => open_validated_ring(path, args.width, args.height, args.format).map(Some),
            None => validate_surface_dims("Hello", args.width, args.height).map(|()| None),
        };
        match opened_ring {
            Ok(opened) => {
                let id = SurfaceId(shared.next_surface_id.fetch_add(1, Ordering::Relaxed));
                if let Ok(mut map) = shared.clients.lock() {
                    if shared.shutdown.load(Ordering::Acquire) {
                        return ControlFlow::Break(());
                    }
                    map.insert(id, Arc::clone(outbox));
                }
                self.surface_id = Some(id);
                let _ = stream.set_read_timeout(None);
                self.ring_reader = opened;
                self.premultiplied = args.premultiplied;
                self.last_delivered_serial = 0;
                outbox.push(SurfacePortResponse::Welcome {
                    surface: id,
                    protocol_version: PROTOCOL_VERSION,
                });
                shared.push_event(ExternalSurfaceEvent::Connected {
                    surface: id,
                    meta: args.meta,
                    client_clipboard_chords: args.client_clipboard_chords,
                });
                ControlFlow::Continue(())
            }
            Err(err) => {
                outbox.push(SurfacePortResponse::Error { message: err });
                ControlFlow::Break(())
            }
        }
    }

    fn on_resize_ring(
        &mut self,
        ring_path: &str,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        outbox: &ClientOutbox,
    ) {
        if self.surface_id.is_none() {
            outbox.push(SurfacePortResponse::Error {
                message: "ResizeRing received before Hello".to_owned(),
            });
            return;
        }
        match open_validated_ring(ring_path, width, height, format) {
            Ok(opened) => {
                self.ring_reader = Some(opened);
                self.premultiplied = premultiplied;
                self.last_delivered_serial = 0;
            }
            Err(err) => {
                outbox.push(SurfacePortResponse::Error { message: err });
            }
        }
    }

    fn on_frame_ready(
        &mut self,
        slot: usize,
        serial: u64,
        ack_configure: Option<u64>,
        scale_factor: Option<f32>,
        shared: &ServerShared,
        outbox: &ClientOutbox,
    ) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "FrameReady received before Hello".to_owned(),
            });
            return;
        };
        let Some(ring) = self.ring_reader.as_ref() else {
            outbox.push(SurfacePortResponse::Error {
                message: "FrameReady received without an open SHM ring".to_owned(),
            });
            return;
        };
        if slot >= RING_SLOTS {
            outbox.push(SurfacePortResponse::Error {
                message: format!("invalid FrameReady slot {slot}"),
            });
            return;
        }
        let frame_res = match ring.read_slot_with_serial(slot, self.premultiplied) {
            Ok(Some((frame, actual_serial))) => Ok(Some((frame, actual_serial))),
            Ok(None) => ring.read_latest_with_premultiplied(self.premultiplied),
            Err(e) => Err(e),
        };
        match frame_res {
            Ok(Some((frame, actual_serial))) => {
                if actual_serial > self.last_delivered_serial {
                    self.last_delivered_serial = actual_serial;
                    // Attach explicit ack_configure when matched or carried forward from a coalesced frame.
                    let matched_ack = (actual_serial == serial).then_some(ack_configure).flatten();
                    let effective_ack = match (self.carried_ack.take(), matched_ack) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (Some(a), None) => Some(a),
                        (None, b) => b,
                    };
                    shared.push_event(ExternalSurfaceEvent::Frame {
                        surface: id,
                        frame,
                        serial: actual_serial,
                        ack_configure: effective_ack,
                        scale_factor: sanitize_scale_factor(scale_factor),
                    });
                } else if let Some(ack) = ack_configure {
                    self.carried_ack = Some(self.carried_ack.map_or(ack, |prev| prev.max(ack)));
                }
            }
            Ok(None) => {}
            Err(err) => {
                outbox.push(SurfacePortResponse::Error { message: err });
            }
        }
    }

    fn on_gpu_frame_ready(
        &mut self,
        args: GpuFrameArgs,
        shared: &ServerShared,
        outbox: &ClientOutbox,
    ) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "GpuFrameReady received before Hello".to_owned(),
            });
            return;
        };
        if let Err(err) = validate_gpu_frame(
            args.iosurface_id,
            args.width,
            args.height,
            args.src_crop,
            args.overlay,
        ) {
            if args.iosurface_id != 0 {
                outbox.push(SurfacePortResponse::GpuFrameReleased {
                    iosurface_id: args.iosurface_id,
                    serial: args.serial,
                });
            }
            outbox.push(SurfacePortResponse::Error { message: err });
            return;
        }
        if let Some(ov_id) = args.overlay {
            if !self.overlays.contains(&ov_id) {
                outbox.push(SurfacePortResponse::GpuFrameReleased {
                    iosurface_id: args.iosurface_id,
                    serial: args.serial,
                });
                outbox.push(SurfacePortResponse::Error {
                    message: format!("GpuFrameReady for unregistered overlay {ov_id}"),
                });
                return;
            }
        }
        if args.serial <= self.last_gpu_serial {
            if args.overlay.is_none() {
                if let Some(ack) = args.ack_configure {
                    self.carried_ack = Some(self.carried_ack.map_or(ack, |prev| prev.max(ack)));
                }
            }
            outbox.push(SurfacePortResponse::GpuFrameReleased {
                iosurface_id: args.iosurface_id,
                serial: args.serial,
            });
            return;
        }
        self.last_gpu_serial = args.serial;
        let effective_ack = if args.overlay.is_none() {
            match (self.carried_ack.take(), args.ack_configure) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            }
        } else {
            None
        };
        shared.push_event(ExternalSurfaceEvent::GpuFrame {
            surface: id,
            handle: GpuSurfaceHandle::IoSurface {
                iosurface_id: args.iosurface_id,
                width: args.width,
                height: args.height,
                format: args.format,
                premultiplied: args.premultiplied,
            },
            serial: args.serial,
            ack_configure: effective_ack,
            scale_factor: sanitize_scale_factor(args.scale_factor),
            src_crop: args.src_crop,
            overlay: args.overlay,
        });
    }

    fn on_update_meta(
        &self,
        title: Option<String>,
        urgent: Option<bool>,
        shared: &ServerShared,
        outbox: &ClientOutbox,
    ) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "UpdateMeta received before Hello".to_owned(),
            });
            return;
        };
        shared.push_event(ExternalSurfaceEvent::MetaUpdated {
            surface: id,
            title,
            urgent,
        });
    }

    fn on_set_cursor(&self, cursor: PaneCursor, shared: &ServerShared, outbox: &ClientOutbox) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "SetCursor received before Hello".to_owned(),
            });
            return;
        };
        if let Err(err) = cursor.validate_wire() {
            outbox.push(SurfacePortResponse::Error { message: err });
            return;
        }
        shared.push_event(ExternalSurfaceEvent::CursorChanged {
            surface: id,
            cursor,
        });
    }

    fn on_set_clipboard(
        &self,
        text: String,
        primary: bool,
        shared: &ServerShared,
        outbox: &ClientOutbox,
    ) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "SetClipboard received before Hello".to_owned(),
            });
            return;
        };
        if text.len() > MAX_INLINE_CLIPBOARD_BYTES {
            outbox.push(SurfacePortResponse::Error {
                message: format!(
                    "SetClipboard payload {} bytes exceeds {MAX_INLINE_CLIPBOARD_BYTES}-byte cap",
                    text.len()
                ),
            });
            return;
        }
        if text.is_empty() {
            return;
        }
        shared.push_event(ExternalSurfaceEvent::ClipboardSet {
            surface: id,
            text,
            primary,
        });
    }

    fn on_set_ime_area(&self, rect: [f32; 4], shared: &ServerShared, outbox: &ClientOutbox) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "SetImeArea received before Hello".to_owned(),
            });
            return;
        };
        if !rect.iter().all(|v| v.is_finite()) || rect[2] < 0.0 || rect[3] < 0.0 {
            outbox.push(SurfacePortResponse::Error {
                message: format!("invalid SetImeArea rect {rect:?}"),
            });
            return;
        }
        shared.push_event(ExternalSurfaceEvent::ImeAreaSet { surface: id, rect });
    }

    fn on_upsert_overlay(
        &mut self,
        overlay: OverlayPlacement,
        shared: &ServerShared,
        outbox: &ClientOutbox,
    ) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "UpsertOverlay received before Hello".to_owned(),
            });
            return;
        };
        if let Err(err) = overlay.validate(MAX_RING_DIM) {
            outbox.push(SurfacePortResponse::Error { message: err });
            return;
        }
        if !self.overlays.contains(&overlay.id) && self.overlays.len() >= MAX_OVERLAYS_PER_PANE {
            outbox.push(SurfacePortResponse::Error {
                message: format!(
                    "overlay limit ({MAX_OVERLAYS_PER_PANE}) exceeded for surface {id:?}"
                ),
            });
            return;
        }
        self.overlays.insert(overlay.id);
        shared.push_event(ExternalSurfaceEvent::OverlayUpserted {
            surface: id,
            overlay,
        });
    }

    fn on_remove_overlay(&mut self, ov_id: u32, shared: &ServerShared, outbox: &ClientOutbox) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "RemoveOverlay received before Hello".to_owned(),
            });
            return;
        };
        if ov_id == 0 {
            outbox.push(SurfacePortResponse::Error {
                message: "RemoveOverlay id 0 is reserved for the main pane".to_owned(),
            });
            return;
        }
        if self.overlays.remove(&ov_id) {
            shared.push_event(ExternalSurfaceEvent::OverlayRemoved {
                surface: id,
                id: ov_id,
            });
        }
    }

    fn on_set_fullscreen(&self, fullscreen: bool, shared: &ServerShared, outbox: &ClientOutbox) {
        let Some(id) = self.surface_id else {
            outbox.push(SurfacePortResponse::Error {
                message: "SetFullscreen received before Hello".to_owned(),
            });
            return;
        };
        shared.push_event(ExternalSurfaceEvent::FullscreenRequested {
            surface: id,
            fullscreen,
        });
    }

    fn disconnect(&self, shared: &ServerShared) {
        if let Some(id) = self.surface_id {
            if let Ok(mut map) = shared.clients.lock() {
                map.remove(&id);
            }
            shared.push_event(ExternalSurfaceEvent::Disconnected { surface: id });
        }
    }
}

fn handle_producer(stream: UnixStream, shared: Arc<ServerShared>) {
    let Ok(mut write_stream) = stream.try_clone() else {
        return;
    };
    let Ok(ctl_stream) = stream.try_clone() else {
        return;
    };
    let outbox = Arc::new(ClientOutbox::new(ctl_stream));
    let outbox_w = Arc::clone(&outbox);
    let writer_handle = thread::Builder::new()
        .name("glyph-port-surface-writer".to_owned())
        .spawn(move || {
            while let Some(msg) = outbox_w.pop_blocking() {
                if write_json_line(&mut write_stream, &msg).is_err() {
                    let _ = write_stream.shutdown(Shutdown::Both);
                    break;
                }
            }
        })
        .ok();

    let mut reader = BufReader::new(stream);
    let mut line_buf: Vec<u8> = Vec::new();
    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut session = ProducerSession::default();

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        if session.surface_id.is_none() {
            // Until Hello, a read waits at most until the handshake deadline; after it, reads
            // block until the producer sends, closes, or `Drop` shuts the stream down.
            let Some(left) = handshake_deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                outbox.push(SurfacePortResponse::Error {
                    message: "SurfacePort Hello handshake timed out".to_owned(),
                });
                break;
            };
            let _ = reader.get_ref().set_read_timeout(Some(left));
        }
        let line =
            match read_line_persistent(&mut reader, &mut line_buf, MAX_SURFACE_PORT_LINE_BYTES) {
                LineRead::Line(s) => s,
                LineRead::Eof => break,
                LineRead::Timeout => continue,
                LineRead::TooLong => {
                    outbox.push(SurfacePortResponse::Error {
                        message: "SurfacePort request exceeds maximum line length".to_owned(),
                    });
                    break;
                }
                LineRead::Err(_) => break,
            };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: SurfacePortRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                outbox.push(SurfacePortResponse::Error {
                    message: format!("invalid SurfacePort request: {err}"),
                });
                continue;
            }
        };

        if session
            .handle_request(req, reader.get_ref(), &shared, &outbox)
            .is_break()
        {
            break;
        }
    }

    session.disconnect(&shared);
    // Let the writer thread flush any final queued Error/CloseRequested before closing the socket.
    outbox.finish();
    if let Some(handle) = writer_handle {
        let _ = handle.join();
    }
    outbox.close();
}
