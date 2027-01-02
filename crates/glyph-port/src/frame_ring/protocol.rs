//! SurfacePort wire messages, latest-frame-wins event queue, priority-aware client outbox,
//! and persistent newline-delimited JSON framing helpers.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, ErrorKind, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use glyph_wm::{SurfaceId, WindowConfigure};
use serde::{Deserialize, Serialize};

use super::shm::MAX_RING_DIM;
use crate::control::encode_line;
use crate::gpu_handle::GpuSurfaceHandle;
use crate::pane::{validate_src_crop, OverlayPlacement, PaneCursor};
use crate::surface::{PixelFormat, PixelFrame, SurfaceInput, SurfaceMeta};

fn is_false(b: &bool) -> bool {
    !*b
}

/// Maximum single JSON line accepted on the SurfacePort control socket (64 KiB).
pub const MAX_SURFACE_PORT_LINE_BYTES: usize = 64 * 1024;

/// Maximum concurrent external producers accepted by [`super::SurfacePortServer`].
pub const MAX_CONCURRENT_PRODUCERS: usize = 32;

pub(super) const DEFAULT_SURFACE_ID_START: u64 = 1_000_000;
pub(super) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_QUEUE_CAP: usize = 256;
const MAX_QUEUED_CONTROL_EVENTS: usize = 4096;

/// Wire message sent by an external producer over the SurfacePort Unix socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SurfacePortRequest {
    Hello {
        protocol_version: u32,
        meta: SurfaceMeta,
        /// Private `0o600` SHM `FrameRing` path (`None` for GPU-only producers using
        /// `GpuFrameReady` without allocating an SHM ring file).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ring_path: Option<String>,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        /// When `true`, Stage forwards raw paste chords (`Cmd+V`/`Ctrl+V`) as key events instead
        /// of intercepting them into `SurfaceInput::Paste`, allowing same-host producers (such as
        /// `glyph-web` / CEF) to handle rich DOM/image paste directly.
        #[serde(default, skip_serializing_if = "is_false")]
        client_clipboard_chords: bool,
    },
    ResizeRing {
        ring_path: String,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
    },
    FrameReady {
        slot: usize,
        serial: u64,
        ack_configure: Option<u64>,
        /// Optional backing buffer scale factor (`physical_px / logical_px`, e.g. `2.0` on Retina).
        /// Omitted (`None`) by legacy 1.0x producers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale_factor: Option<f32>,
    },
    /// A zero-copy GPU frame: a macOS global `IOSurface` the producer finished rendering,
    /// imported by the compositor with `IOSurfaceLookup` (no pixels cross the socket or SHM).
    /// `serial` is the producer's own, increasing per GPU frame; stale serials only carry
    /// their `ack_configure` forward and release immediately. Accepted on every OS (the import
    /// refuses it off macOS).
    GpuFrameReady {
        iosurface_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        serial: u64,
        ack_configure: Option<u64>,
        /// Optional backing buffer scale factor (`physical_px / logical_px`, e.g. `2.0` on Retina).
        /// Omitted (`None`) by legacy 1.0x producers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale_factor: Option<f32>,
        /// Optional buffer-pixel source crop `[x, y, width, height]` inside the backing surface.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        src_crop: Option<[u32; 4]>,
        /// When `Some(id)`, publishes pixels for overlay `id` (registered via `UpsertOverlay`)
        /// instead of the main pane (`None`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overlay: Option<u32>,
    },
    UpdateMeta {
        title: Option<String>,
        urgent: Option<bool>,
    },
    /// Request a named, hidden, or inline custom cursor while the pointer hovers this pane.
    SetCursor {
        cursor: PaneCursor,
    },
    /// Write UTF-8 text (up to `MAX_INLINE_CLIPBOARD_BYTES`) to the host clipboard (`primary:
    /// false`) or Linux `PRIMARY` selection (`primary: true`). Honored only while focused.
    SetClipboard {
        text: String,
        #[serde(default, skip_serializing_if = "is_false")]
        primary: bool,
    },
    /// Report the active text-input caret rectangle `[x, y, width, height]` in pane content-local
    /// logical pixels so Stage positions the OS IME candidate popup accurately.
    SetImeArea {
        rect: [f32; 4],
    },
    /// Create or update placement/stacking for a child overlay (`id != 0`) anchored to this pane.
    UpsertOverlay {
        overlay: OverlayPlacement,
    },
    /// Remove a previously registered child overlay (`id != 0`) and release its texture/GPU frame.
    RemoveOverlay {
        id: u32,
    },
    /// Ask Stage to enter (`true`) or exit (`false`) fullscreen for this pane (e.g. HTML5
    /// `<video>.requestFullscreen()`). Honored on entry only while focused; Stage always
    /// answers with a `Configure` reflecting the resulting fullscreen state.
    SetFullscreen {
        fullscreen: bool,
    },
    Bye,
}

/// Wire message sent by the compositor back to an external producer over the SurfacePort socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SurfacePortResponse {
    Welcome {
        surface: SurfaceId,
        protocol_version: u32,
    },
    Configure {
        configure: WindowConfigure,
        /// Hosting output's display DPI scale factor (e.g. `1.0`, `2.0`).
        /// Omitted (`None`) by legacy servers (producers default to `1.0`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale_factor: Option<f32>,
    },
    /// Surface visibility transition (`false` when hidden on an inactive workspace/tab or
    /// occluded output so producers can drop to 0 Hz idle).
    Visibility {
        visible: bool,
    },
    Focus {
        focused: bool,
    },
    Input {
        event: SurfaceInput,
    },
    /// Signals that the compositor is completely finished sampling the GPU surface submitted in
    /// `GpuFrameReady { iosurface_id, serial }` (GPU work done, superseded before import, or
    /// import failed), so the producer may safely reuse or release that backing `IOSurface`.
    GpuFrameReleased {
        iosurface_id: u32,
        serial: u64,
    },
    /// Paced presentation feedback sent once per newly presented frame serial after swapchain
    /// present, carrying the hosting output's target display refresh rate in Hz (e.g. `60`/`120`).
    FramePresented {
        serial: u64,
        refresh_hz: u16,
    },
    /// Compositor requests that any active grabbing overlays on this pane close (outside click,
    /// focus loss, or pane hide).
    DismissOverlays,
    CloseRequested,
    Error {
        message: String,
    },
}

/// Events drained by `glyph-host` from [`super::SurfacePortServer`].
///
/// Not `Clone`: a [`ExternalSurfaceEvent::GpuFrame`] may own a DMA-BUF fd.
#[derive(Debug)]
pub enum ExternalSurfaceEvent {
    Connected {
        surface: SurfaceId,
        meta: SurfaceMeta,
        client_clipboard_chords: bool,
    },
    Frame {
        surface: SurfaceId,
        frame: PixelFrame,
        serial: u64,
        ack_configure: Option<u64>,
        scale_factor: Option<f32>,
    },
    /// A zero-copy GPU frame, coalesced per `(surface, overlay)`: per layer, the latest frame of
    /// either kind wins.
    GpuFrame {
        surface: SurfaceId,
        handle: GpuSurfaceHandle,
        serial: u64,
        ack_configure: Option<u64>,
        scale_factor: Option<f32>,
        src_crop: Option<[u32; 4]>,
        overlay: Option<u32>,
    },
    MetaUpdated {
        surface: SurfaceId,
        title: Option<String>,
        urgent: Option<bool>,
    },
    CursorChanged {
        surface: SurfaceId,
        cursor: PaneCursor,
    },
    ClipboardSet {
        surface: SurfaceId,
        text: String,
        primary: bool,
    },
    ImeAreaSet {
        surface: SurfaceId,
        rect: [f32; 4],
    },
    OverlayUpserted {
        surface: SurfaceId,
        overlay: OverlayPlacement,
    },
    OverlayRemoved {
        surface: SurfaceId,
        id: u32,
    },
    FullscreenRequested {
        surface: SurfaceId,
        fullscreen: bool,
    },
    Disconnected {
        surface: SurfaceId,
    },
}

enum QueuedExternal {
    Event(ExternalSurfaceEvent),
    FrameSlot(SurfaceId, Option<u32>),
}

/// A frame's content: CPU pixels or a zero-copy GPU handle.
enum PendingContent {
    Pixels(PixelFrame),
    Gpu(GpuSurfaceHandle),
}

struct PendingExternalFrame {
    content: PendingContent,
    serial: u64,
    ack_configure: Option<u64>,
    scale_factor: Option<f32>,
    src_crop: Option<[u32; 4]>,
}

/// Ordered event queue with latest-frame-wins coalescing per `(surface, overlay)` layer.
#[derive(Default)]
pub(super) struct SurfaceEventQueue {
    items: VecDeque<QueuedExternal>,
    frames: HashMap<(SurfaceId, Option<u32>), PendingExternalFrame>,
}

impl SurfaceEventQueue {
    /// Enqueue one event. When a newer frame supersedes an undrained GPU `IOSurface` frame on the
    /// same `(surface, overlay)` layer — or `OverlayRemoved` drops an undrained overlay GPU frame
    /// — returns `Some((surface, iosurface_id, serial))` so the server can emit `GpuFrameReleased`
    /// immediately.
    pub(super) fn push(&mut self, ev: ExternalSurfaceEvent) -> Option<(SurfaceId, u32, u64)> {
        match ev {
            ExternalSurfaceEvent::Frame {
                surface,
                frame,
                serial,
                ack_configure,
                scale_factor,
            } => self.push_frame(
                surface,
                None,
                PendingContent::Pixels(frame),
                serial,
                ack_configure,
                scale_factor,
                None,
            ),
            ExternalSurfaceEvent::GpuFrame {
                surface,
                handle,
                serial,
                ack_configure,
                scale_factor,
                src_crop,
                overlay,
            } => self.push_frame(
                surface,
                overlay,
                PendingContent::Gpu(handle),
                serial,
                ack_configure,
                scale_factor,
                src_crop,
            ),
            other => self.push_event(other),
        }
    }

    /// Latest-frame-wins per `(surface, overlay)` layer, across CPU and GPU frames alike.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal frame-slot insert carries exact wire metadata for coalescing"
    )]
    fn push_frame(
        &mut self,
        surface: SurfaceId,
        overlay: Option<u32>,
        content: PendingContent,
        serial: u64,
        ack_configure: Option<u64>,
        scale_factor: Option<f32>,
        src_crop: Option<[u32; 4]>,
    ) -> Option<(SurfaceId, u32, u64)> {
        let key = (surface, overlay);
        let prev = self.frames.insert(
            key,
            PendingExternalFrame {
                content,
                serial,
                ack_configure,
                scale_factor,
                src_crop,
            },
        );
        let mut superseded_gpu = None;
        if let Some(old) = prev {
            if let PendingContent::Gpu(GpuSurfaceHandle::IoSurface { iosurface_id, .. }) =
                old.content
            {
                superseded_gpu = Some((surface, iosurface_id, old.serial));
            }
            // Preserve the highest explicit configure ack across coalesced main-pane frames.
            if overlay.is_none() {
                if let Some(cur) = self.frames.get_mut(&key) {
                    cur.ack_configure = match (old.ack_configure, cur.ack_configure) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                }
            }
            // Move FrameSlot to the back so intervening control events stay ahead of the newer frame.
            self.items.retain(
                |item| !matches!(item, QueuedExternal::FrameSlot(s, o) if *s == surface && *o == overlay),
            );
        }
        self.items
            .push_back(QueuedExternal::FrameSlot(surface, overlay));
        superseded_gpu
    }

    fn push_event(&mut self, ev: ExternalSurfaceEvent) -> Option<(SurfaceId, u32, u64)> {
        let mut released = None;
        match &ev {
            ExternalSurfaceEvent::OverlayRemoved { surface, id } => {
                let key = (*surface, Some(*id));
                if let Some(old) = self.frames.remove(&key) {
                    if let PendingContent::Gpu(GpuSurfaceHandle::IoSurface {
                        iosurface_id, ..
                    }) = old.content
                    {
                        released = Some((*surface, iosurface_id, old.serial));
                    }
                }
                self.items.retain(|item| {
                    !matches!(item, QueuedExternal::FrameSlot(s, o) if *s == *surface && *o == Some(*id))
                });
            }
            ExternalSurfaceEvent::Disconnected { surface } => {
                let target = *surface;
                self.frames.retain(|(s, _), _| *s != target);
                self.items.retain(
                    |item| !matches!(item, QueuedExternal::FrameSlot(s, _) if *s == target),
                );
            }
            _ => {}
        }
        if self.items.len() >= MAX_QUEUED_CONTROL_EVENTS {
            if let Some(pos) = self.items.iter().position(|item| {
                matches!(
                    item,
                    QueuedExternal::Event(
                        ExternalSurfaceEvent::MetaUpdated { .. }
                            | ExternalSurfaceEvent::CursorChanged { .. }
                            | ExternalSurfaceEvent::ImeAreaSet { .. }
                    )
                )
            }) {
                self.items.remove(pos);
            }
        }
        self.items.push_back(QueuedExternal::Event(ev));
        released
    }

    pub(super) fn pop_front(&mut self) -> Option<ExternalSurfaceEvent> {
        while let Some(item) = self.items.pop_front() {
            match item {
                QueuedExternal::Event(ev) => return Some(ev),
                QueuedExternal::FrameSlot(surface, overlay) => {
                    if let Some(pf) = self.frames.remove(&(surface, overlay)) {
                        return Some(match pf.content {
                            PendingContent::Pixels(frame) => ExternalSurfaceEvent::Frame {
                                surface,
                                frame,
                                serial: pf.serial,
                                ack_configure: pf.ack_configure,
                                scale_factor: pf.scale_factor,
                            },
                            PendingContent::Gpu(handle) => ExternalSurfaceEvent::GpuFrame {
                                surface,
                                handle,
                                serial: pf.serial,
                                ack_configure: pf.ack_configure,
                                scale_factor: pf.scale_factor,
                                src_crop: pf.src_crop,
                                overlay,
                            },
                        });
                    }
                }
            }
        }
        None
    }

    pub(super) fn drain(&mut self) -> Vec<ExternalSurfaceEvent> {
        let mut out = Vec::with_capacity(self.items.len());
        while let Some(ev) = self.pop_front() {
            out.push(ev);
        }
        out
    }
}

/// Priority-aware bounded outbox to one producer (never lets `Input` floods drop `Configure`/`CloseRequested`).
pub(super) struct ClientOutbox {
    queue: Mutex<(VecDeque<SurfacePortResponse>, bool)>,
    cv: Condvar,
    stream: UnixStream,
}

impl ClientOutbox {
    pub(super) fn new(stream: UnixStream) -> Self {
        Self {
            queue: Mutex::new((VecDeque::new(), false)),
            cv: Condvar::new(),
            stream,
        }
    }

    pub(super) fn push(&self, msg: SurfacePortResponse) {
        let is_input = matches!(msg, SurfacePortResponse::Input { .. });
        let mut guard = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.1 {
            return;
        }
        if guard.0.len() >= RESPONSE_QUEUE_CAP {
            if is_input {
                // Drop incoming input when the producer is backed up.
                return;
            }
            // Control message (Configure/CloseRequested/Welcome): evict oldest Input if any.
            if let Some(pos) = guard
                .0
                .iter()
                .position(|m| matches!(m, SurfacePortResponse::Input { .. }))
            {
                guard.0.remove(pos);
            } else if guard.0.len() >= RESPONSE_QUEUE_CAP * 2 {
                return;
            }
        }
        guard.0.push_back(msg);
        self.cv.notify_one();
    }

    pub(super) fn pop_blocking(&self) -> Option<SurfacePortResponse> {
        let mut guard = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(msg) = guard.0.pop_front() {
                return Some(msg);
            }
            if guard.1 {
                return None;
            }
            guard = self
                .cv
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Signal the writer thread to finish draining queued messages and then exit cleanly.
    pub(super) fn finish(&self) {
        let mut guard = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.1 = true;
        self.cv.notify_all();
    }

    /// Immediately shut down the socket and wake the writer thread (used by Drop / disconnect).
    pub(super) fn close(&self) {
        self.finish();
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Persistent line reader that preserves partial bytes across `WouldBlock`/`TimedOut` retries.
pub(super) enum LineRead {
    Line(String),
    Eof,
    Timeout,
    TooLong,
    Err(std::io::Error),
}

pub(super) fn read_line_persistent<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> LineRead {
    loop {
        if buf.len() > max_bytes {
            buf.clear();
            return LineRead::TooLong;
        }
        let avail = match reader.fill_buf() {
            Ok(&[]) => {
                if buf.is_empty() {
                    return LineRead::Eof;
                }
                let raw = std::mem::take(buf);
                return match String::from_utf8(raw) {
                    Ok(s) => LineRead::Line(s),
                    Err(e) => LineRead::Err(std::io::Error::new(ErrorKind::InvalidData, e)),
                };
            }
            Ok(slice) => slice,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return LineRead::Timeout;
            }
            Err(e) => return LineRead::Err(e),
        };
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                buf.clear();
                return LineRead::TooLong;
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            let raw = std::mem::take(buf);
            return match String::from_utf8(raw) {
                Ok(s) => LineRead::Line(s),
                Err(e) => LineRead::Err(std::io::Error::new(ErrorKind::InvalidData, e)),
            };
        }
        let n = avail.len();
        if buf.len().saturating_add(n) > max_bytes {
            reader.consume(n);
            buf.clear();
            return LineRead::TooLong;
        }
        buf.extend_from_slice(avail);
        reader.consume(n);
    }
}

/// Validate positive, bounded surface pixel dimensions (`1..=MAX_RING_DIM`).
pub(super) fn validate_surface_dims(what: &str, width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 || width > MAX_RING_DIM || height > MAX_RING_DIM {
        return Err(format!(
            "{what} size {width}x{height} outside 1..={MAX_RING_DIM}"
        ));
    }
    Ok(())
}

/// Sanitize an optional producer-supplied backing scale factor (`0.25..=16.0`, dropping NaN/<=0).
#[must_use]
pub(super) fn sanitize_scale_factor(scale_factor: Option<f32>) -> Option<f32> {
    scale_factor
        .filter(|s| s.is_finite() && *s > 0.0)
        .map(|s| s.clamp(0.25, 16.0))
}

/// Refuse a `GpuFrameReady` naming no surface, an empty / over-limit size, an out-of-bounds
/// `src_crop`, or reserved overlay id `0`.
pub(super) fn validate_gpu_frame(
    iosurface_id: u32,
    width: u32,
    height: u32,
    src_crop: Option<[u32; 4]>,
    overlay: Option<u32>,
) -> Result<(), String> {
    if iosurface_id == 0 {
        return Err("GpuFrameReady with IOSurface id 0".to_owned());
    }
    if overlay == Some(0) {
        return Err("GpuFrameReady overlay id 0 is reserved for the main pane".to_owned());
    }
    validate_surface_dims("GpuFrameReady", width, height)?;
    if let Some(crop) = src_crop {
        validate_src_crop(crop, width, height)?;
    }
    Ok(())
}

pub(super) fn write_json_line<T: Serialize>(
    stream: &mut UnixStream,
    value: &T,
) -> std::io::Result<()> {
    let encoded = encode_line(value).map_err(std::io::Error::other)?;
    stream.write_all(encoded.as_bytes())?;
    stream.flush()
}
