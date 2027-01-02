//! Threaded host-side [`RemoteStreamClient`] and its reader/writer I/O loops.

use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::frame_ring::MAX_RING_DIM;
use crate::pane::{truncate_utf8_bytes, MAX_INLINE_CLIPBOARD_BYTES};
use crate::surface::SurfaceInput;

use super::endpoint::{apply_decoded_inbound, decode_inbound_packet};
use super::protocol::{RemotePacket, RemoteStreamEvent, STREAM_WRITE_TIMEOUT};
use super::queue::{
    OutboundChannel, OutboundTxEffects, OutboundTxFramer, OutboundTxStep, RemoteEventQueue,
    TxShutdown,
};
use super::transport::{validate_remote_addr, RemoteTransport, ShutdownReader};
use super::wire::read_packet;

/// Shared thread-coordination state owned by [`RemoteStreamClient`] and its reader/writer threads.
pub(super) struct SharedStreamState {
    pub(super) shutdown: AtomicBool,
    pub(super) closed: AtomicBool,
    pub(super) closed_emitted: AtomicBool,
    pub(super) events: (Mutex<RemoteEventQueue>, Condvar),
    pub(super) outbound: OutboundChannel,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl SharedStreamState {
    pub(super) fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            shutdown: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            closed_emitted: AtomicBool::new(false),
            events: (Mutex::new(RemoteEventQueue::default()), Condvar::new()),
            outbound: OutboundChannel::default(),
            wake,
        }
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
    }

    fn wake_and_notify(&self) {
        (self.wake)();
        self.events.1.notify_one();
    }

    fn push_event_quiet(&self, ev: RemoteStreamEvent) {
        let mut q = self
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.push_event(ev);
    }

    fn push_event(&self, ev: RemoteStreamEvent) {
        self.push_event_quiet(ev);
        self.wake_and_notify();
    }

    fn emit_closed_once(&self, reason: Option<String>) {
        if !self.is_shutdown() && !self.closed_emitted.swap(true, Ordering::AcqRel) {
            self.push_event(RemoteStreamEvent::Closed { reason });
        }
    }

    fn drain_events(&self) -> Vec<RemoteStreamEvent> {
        let mut q = self
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.drain()
    }

    fn recv_event_timeout(&self, timeout: Duration) -> Option<RemoteStreamEvent> {
        let deadline = Instant::now() + timeout;
        let mut q = self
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
}

/// Host-side client for a framed v2 `TileBatch` remote pixel stream over an injected `UnixStream`
/// (`data.sock`), a local Unix socket path, or loopback TCP.
///
/// Decodes incoming `Raw` / `Rle4` / `Deflate` / `SOLID_FILL` [`super::TileBatch`]es off the UI
/// thread into a FIFO [`crate::surface::PixelBatch`] mailbox (with `FULL_FRAME` superseding and
/// overflow `RequestFull`) and routes outbound `BatchAck` / control / coalesced `Input` packets
/// through a priority queue.
pub struct RemoteStreamClient {
    addr: String,
    transport_ctl: Arc<Mutex<Option<RemoteTransport>>>,
    shared: Arc<SharedStreamState>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

impl RemoteStreamClient {
    /// Attach directly to an already-connected [`UnixStream`] (for example an in-place upgraded
    /// `data.sock` channel opened by `glyph-host`) without adding bus or network dependencies to
    /// `glyph-port`.
    ///
    /// Emits [`RemoteStreamEvent::Connected`] immediately once background I/O threads start.
    pub fn from_unix_stream(
        stream: UnixStream,
        label: String,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let transport = RemoteTransport::Unix(stream);
        let read_transport = transport
            .try_clone()
            .map_err(|e| format!("failed cloning remote Unix stream for read: {e}"))?;
        let mut write_transport = transport
            .try_clone()
            .map_err(|e| format!("failed cloning remote Unix stream for write: {e}"))?;
        let _ = read_transport.set_read_timeout(None);
        let _ = write_transport.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));

        let transport_ctl = Arc::new(Mutex::new(Some(transport)));
        let shared = Arc::new(SharedStreamState::new(wake));

        // Queue `Connected` before spawning I/O threads so an immediate peer reset/EOF on the
        // writer or reader thread can never enqueue `Closed` ahead of `Connected`.
        shared.push_event_quiet(RemoteStreamEvent::Connected);

        let shared_w = Arc::clone(&shared);
        let writer_thread = thread::Builder::new()
            .name("glyph-port-remote-writer".to_owned())
            .spawn(move || {
                writer_loop(&mut write_transport, &shared_w);
            })
            .map_err(|e| format!("failed spawning remote stream writer thread: {e}"))?;

        shared.wake_and_notify();

        let shared_r = Arc::clone(&shared);
        let reader_thread = match thread::Builder::new()
            .name("glyph-port-remote-reader".to_owned())
            .spawn(move || {
                reader_loop(read_transport, Arc::clone(&shared_r));
                shared_r.outbound.close();
            }) {
            Ok(t) => t,
            Err(e) => {
                shared.shutdown.store(true, Ordering::Release);
                shared.outbound.close();
                let _ = writer_thread.join();
                return Err(format!("failed spawning remote stream reader thread: {e}"));
            }
        };

        Ok(Self {
            addr: label,
            transport_ctl,
            shared,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
        })
    }

    /// Dial a Unix stream via `opener` on a background thread (for `<bus_dir>/data.sock`
    /// upgrades without blocking Stage's UI thread), then run the standard reader/writer loops.
    ///
    /// Emits [`RemoteStreamEvent::Connected`] on success or [`RemoteStreamEvent::Closed`] on error.
    pub fn from_unix_opener_background<F>(
        label: String,
        wake: Arc<dyn Fn() + Send + Sync>,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<UnixStream, String> + Send + 'static,
    {
        Self::connect_background_inner(label, wake, move || opener().map(RemoteTransport::Unix))
    }

    /// Validate `addr` and connect on a background thread so UI threads never block on network I/O.
    ///
    /// Emits [`RemoteStreamEvent::Connected`] on success or [`RemoteStreamEvent::Closed`] on error.
    pub fn connect_background(
        addr: &str,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        validate_remote_addr(addr)?;
        let addr_owned = addr.trim().to_owned();
        let addr_bg = addr_owned.clone();
        Self::connect_background_inner(addr_owned, wake, move || RemoteTransport::connect(&addr_bg))
    }

    fn connect_background_inner<F>(
        label: String,
        wake: Arc<dyn Fn() + Send + Sync>,
        connect_fn: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<RemoteTransport, String> + Send + 'static,
    {
        let transport_ctl: Arc<Mutex<Option<RemoteTransport>>> = Arc::new(Mutex::new(None));
        let shared = Arc::new(SharedStreamState::new(wake));

        let transport_bg = Arc::clone(&transport_ctl);
        let shared_bg = Arc::clone(&shared);

        let reader_thread = thread::Builder::new()
            .name("glyph-port-remote-bg".to_owned())
            .spawn(move || {
                let transport = match connect_fn() {
                    Ok(t) => t,
                    Err(err) => {
                        shared_bg.mark_closed();
                        shared_bg.outbound.close();
                        shared_bg.emit_closed_once(Some(err));
                        return;
                    }
                };
                if shared_bg.is_shutdown() {
                    let _ = transport.shutdown(Shutdown::Both);
                    return;
                }
                let (read_transport, mut write_transport) =
                    match (transport.try_clone(), transport.try_clone()) {
                        (Ok(r), Ok(w)) => (r, w),
                        (Err(e), _) | (_, Err(e)) => {
                            shared_bg.mark_closed();
                            shared_bg.outbound.close();
                            shared_bg.emit_closed_once(Some(format!(
                                "failed cloning remote stream: {e}"
                            )));
                            return;
                        }
                    };
                let _ = read_transport.set_read_timeout(None);
                let _ = write_transport.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));

                {
                    let mut guard = transport_bg
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if shared_bg.is_shutdown() {
                        let _ = transport.shutdown(Shutdown::Both);
                        return;
                    }
                    *guard = Some(transport);
                }

                // Emit `Connected` before spawning the writer thread so an immediate write failure
                // can never enqueue `Closed` ahead of `Connected`.
                shared_bg.push_event(RemoteStreamEvent::Connected);

                let shared_w = Arc::clone(&shared_bg);
                let writer_join = thread::Builder::new()
                    .name("glyph-port-remote-writer".to_owned())
                    .spawn(move || {
                        writer_loop(&mut write_transport, &shared_w);
                    })
                    .ok();

                reader_loop(read_transport, Arc::clone(&shared_bg));
                shared_bg.outbound.close();
                if let Some(j) = writer_join {
                    let _ = j.join();
                }
            })
            .map_err(|e| format!("failed spawning remote stream thread: {e}"))?;

        Ok(Self {
            addr: label,
            transport_ctl,
            shared,
            reader_thread: Some(reader_thread),
            writer_thread: None,
        })
    }

    #[must_use]
    pub fn addr(&self) -> &str {
        &self.addr
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    /// Non-blockingly drain all decoded [`RemoteStreamEvent`]s received since the last drain.
    pub fn drain_events(&self) -> Vec<RemoteStreamEvent> {
        self.shared.drain_events()
    }

    /// Wait up to `timeout` for the next [`RemoteStreamEvent`].
    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<RemoteStreamEvent> {
        self.shared.recv_event_timeout(timeout)
    }

    /// Queue any [`RemotePacket`] for non-blocking prioritized delivery to the remote peer.
    pub fn send(&self, packet: RemotePacket) -> bool {
        self.shared.outbound.push(packet)
    }

    /// Ask the remote producer to configure its stream to logical `width x height` at `scale_fp8`.
    pub fn send_configure(&self, serial: u64, width: u32, height: u32, scale_fp8: u16) -> bool {
        self.send(RemotePacket::Configure {
            serial,
            width,
            height,
            scale_fp8: scale_fp8.max(1),
        })
    }

    /// Acknowledge uploaded batches up through `last_batch_seq` (with an optional receiver
    /// `window` update for sliding-window flow control).
    pub fn send_batch_ack(&self, last_batch_seq: u32, window: Option<u16>) -> bool {
        self.send(RemotePacket::BatchAck {
            last_batch_seq,
            window,
        })
    }

    /// Notify the remote producer whether this window is visible (`false` pauses at `0 bps`).
    pub fn send_visibility(&self, visible: bool) -> bool {
        self.send(RemotePacket::Visibility { visible })
    }

    /// Notify the remote producer whether this pane holds Stage keyboard focus.
    pub fn send_focus(&self, focused: bool) -> bool {
        self.send(RemotePacket::Focus { focused })
    }

    /// Hint the remote producer's target presentation cadence in Hz.
    pub fn send_set_pace(&self, hz: u16) -> bool {
        self.send(RemotePacket::SetPace { hz })
    }

    /// Request a fresh `FULL_FRAME` batch from the remote producer (e.g. after `surface_gen` mismatch).
    pub fn send_request_full(&self, reason: impl Into<String>) -> bool {
        self.send(RemotePacket::RequestFull {
            reason: reason.into(),
        })
    }

    /// Forward a [`SurfaceInput`] event to the remote producer.
    pub fn send_input(&self, event: SurfaceInput) -> bool {
        self.send(RemotePacket::Input { event })
    }

    /// Sync host clipboard text to the remote producer (`<= MAX_INLINE_CLIPBOARD_BYTES`).
    pub fn send_clipboard(&self, text: &str, primary: bool) -> bool {
        let clamped = truncate_utf8_bytes(text, MAX_INLINE_CLIPBOARD_BYTES);
        if clamped.is_empty() {
            return false;
        }
        self.send(RemotePacket::SetClipboard {
            text: clamped.to_owned(),
            primary,
        })
    }

    /// Ask the remote producer to dismiss any active grabbing overlays on this pane.
    pub fn send_dismiss_overlays(&self) -> bool {
        self.send(RemotePacket::DismissOverlays)
    }

    /// Send a graceful `Close` packet to the remote producer.
    pub fn send_close(&self) -> bool {
        self.send(RemotePacket::Close)
    }
}

impl Drop for RemoteStreamClient {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.mark_closed();
        self.shared.outbound.close();
        let connected = if let Ok(guard) = self.transport_ctl.lock() {
            if let Some(t) = guard.as_ref() {
                let _ = t.shutdown(Shutdown::Both);
                true
            } else {
                false
            }
        } else {
            false
        };
        // Only join the reader thread when the transport was already established so shutdown(Both)
        // unblocks read() immediately; if still mid-DNS/TCP connect_background, detach it so
        // closing a slow-connecting remote window never blocks the compositor UI thread.
        if let Some(handle) = self.reader_thread.take() {
            if connected {
                let _ = handle.join();
            }
        }
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
    }
}

pub(super) fn apply_writer_effects(
    transport: &mut RemoteTransport,
    shared: &SharedStreamState,
    effects: OutboundTxEffects,
) {
    if effects.mark_closed {
        shared.mark_closed();
    }
    if effects.close_outbound {
        shared.outbound.close();
    }
    if let Some(reason) = effects.emit_closed {
        shared.emit_closed_once(Some(reason));
    }
    if let Some(how) = effects.shutdown {
        let how = match how {
            TxShutdown::Write => Shutdown::Write,
            TxShutdown::Both => Shutdown::Both,
        };
        let _ = transport.shutdown(how);
    }
}

pub(super) fn writer_loop(write_transport: &mut RemoteTransport, shared: &SharedStreamState) {
    let mut framer = OutboundTxFramer::default();
    loop {
        let step = framer.prepare_tx(
            || {
                let packet = shared.outbound.pop()?;
                (!shared.is_shutdown()).then_some(packet)
            },
            |msg| {
                // Oversized or unserializable outbound control packet (e.g. > 64 KiB paste):
                // no bytes were written, so drop & log without wedging or closing the stream.
                eprintln!("glyph-port: dropping outbound remote packet: {msg}");
            },
        );
        match step {
            OutboundTxStep::Idle => break,
            OutboundTxStep::Stop(effects) => {
                let _ = framer.take_shutdown_write();
                apply_writer_effects(write_transport, shared, effects);
                break;
            }
            OutboundTxStep::WriteReady => {}
        }

        let write_res = {
            let bytes = framer.buffered().unwrap_or(&[]);
            write_transport
                .write_all(bytes)
                .and_then(|()| write_transport.flush())
                .map(|()| bytes.len())
        };
        match write_res {
            Ok(written) => {
                if let Some(effects) = framer.advance(written) {
                    let _ = framer.take_shutdown_write();
                    apply_writer_effects(write_transport, shared, effects);
                    break;
                }
            }
            Err(e) => {
                let effects = framer.on_io_error(format!("failed writing remote packet: {e}"));
                apply_writer_effects(write_transport, shared, effects);
                break;
            }
        }
    }
}

fn reader_loop(transport: RemoteTransport, shared: Arc<SharedStreamState>) {
    let mut reader = ShutdownReader {
        inner: transport,
        shutdown: &shared.shutdown,
    };
    let mut max_dim = MAX_RING_DIM;
    let close_reason: Option<String> = loop {
        if shared.is_shutdown() {
            break None;
        }
        let packet = match read_packet(&mut reader) {
            Ok(p) => p,
            Err(err) => {
                if shared.is_shutdown() {
                    break None;
                }
                break Some(err);
            }
        };
        let decoded = match decode_inbound_packet(packet, &mut max_dim) {
            Ok(d) => d,
            Err(err) => break Some(err),
        };
        let action = {
            let mut q = shared
                .events
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            apply_decoded_inbound(decoded, &mut q)
        };
        if let Some(reply) = action.reply {
            let _ = shared.outbound.push(reply);
        }
        if action.wake {
            shared.wake_and_notify();
        }
        if action.close {
            break None;
        }
    };

    shared.mark_closed();
    shared.emit_closed_once(close_reason);
}
