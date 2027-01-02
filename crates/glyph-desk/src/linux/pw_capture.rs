//! Multi-stream PipeWire 0.10 video capture over ONE XDG Portal `OpenPipeWireRemote` FD.
//!
//! Connects `1..N` `StreamRc` instances (one per shared monitor) to the same `CoreRc` inside ONE
//! `MainLoopRc` thread:
//! - Negotiates zero-copy `SPA_DATA_DmaBuf` with EGL-verified NVIDIA DRM modifiers (eliminating
//!   GPU->CPU readback and `2 GB/s` 4K60 memcpy) while always keeping a transparent non-modifier
//!   `MemFd`/`MemPtr` fallback pod for compositors or GPUs without CUDA-EGL interop.
//! - Negotiates `SPA_META_VideoDamage` and `SPA_META_Cursor`, unioning damage rectangles across
//!   drained buffers and forwarding strictly the newest frame into each monitor's [`FrameMailbox`]
//!   (1-frame capture latency, zero backlog).
//! - Supports per-stream disconnect (`disconnect_stream(idx)`) and virtual-monitor resize
//!   (`request_resize(idx, w, h)`).

use std::cell::RefCell;
use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use glyph_media::linux_cuda::{
    query_dmabuf_egl_modifiers, DamageRect, LinuxDmaBufFrame, DRM_FORMAT_ABGR8888,
    DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XBGR8888,
    DRM_FORMAT_XRGB8888,
};
use glyph_media::wire::monotonic_clock_us;
use glyph_media::{base64_encode, bgra_to_rgba, MediaColorInfo, MediaFrameInput, PairedControlMsg};
use pipewire as pw;
use pw::{properties::properties, spa};
use spa::buffer::meta::{MetaBitmap, MetaCursor, MetaVideoDamage};
use spa::buffer::DataType;
use spa::param::video::VideoFormat;
use spa::pod::Pod;

use super::desk_cursor::{CursorNews, DeskCursor};
use crate::session::FrameMailbox;

/// Maximum `SPA_META_VideoDamage` rectangles retained per frame (bounds allocation/work).
const MAX_DAMAGE_RECTS: usize = 64;

/// Bitmask of `SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY` from `spa/buffer/buffer.h`.
///
/// `libspa` 0.10 exposes `ChunkFlags::CORRUPTED` (`1 << 0`) but omits `EMPTY` (`1 << 1`), while
/// `Chunk::flags()` calls `from_bits_retain` so bit 1 is preserved in `.bits()`.
const INVALID_CHUNK_FLAGS_MASK: i32 =
    (spa::sys::SPA_CHUNK_FLAG_CORRUPTED | spa::sys::SPA_CHUNK_FLAG_EMPTY) as i32;

/// Validate one PipeWire `spa_chunk` before reading pixels from its mapped MemFd.
#[must_use]
fn chunk_has_valid_pixels(
    flags_bits: i32,
    offset: u32,
    size: u32,
    data_len: usize,
    min_bytes: usize,
) -> bool {
    if (flags_bits & INVALID_CHUNK_FLAGS_MASK) != 0 || size == 0 {
        return false;
    }
    let off = offset as usize;
    let sz = size as usize;
    sz >= min_bytes && off.checked_add(sz).is_some_and(|end| end <= data_len)
}

/// Map a PipeWire 32-bit RGB/BGRA [`VideoFormat`] to its DRM fourcc for zero-copy DMA-BUF import.
#[must_use]
fn video_format_to_drm_fourcc(fmt: VideoFormat) -> Option<u32> {
    if fmt == VideoFormat::BGRA {
        Some(DRM_FORMAT_ARGB8888)
    } else if fmt == VideoFormat::BGRx {
        Some(DRM_FORMAT_XRGB8888)
    } else if fmt == VideoFormat::RGBA {
        Some(DRM_FORMAT_ABGR8888)
    } else if fmt == VideoFormat::RGBx {
        Some(DRM_FORMAT_XBGR8888)
    } else {
        None
    }
}

/// Validate a PipeWire single-plane `DataType::DmaBuf` plane before duplicating its FD for
/// zero-copy import (`offset <= i32::MAX` guards EGL `EGLint` attribute casts).
#[must_use]
fn dmabuf_chunk_is_valid(
    flags_bits: i32,
    fd: i32,
    offset: u32,
    size: u32,
    stride: i32,
    width: u32,
) -> bool {
    if (flags_bits & INVALID_CHUNK_FLAGS_MASK) != 0
        || fd < 0
        || offset > i32::MAX as u32
        || size == 0
        || width == 0
    {
        return false;
    }
    let Some(row_bytes) = width.checked_mul(4) else {
        return false;
    };
    stride > 0 && (stride as u32) >= row_bytes
}

/// Validate that a DMA-BUF's kernel-reported backing size (`fstat(2)` `st_size`) covers the
/// negotiated `width x height` 32-bit pixel plane at `(offset, stride)`.
///
/// Drops shrunk transitional buffers from out-of-band resizes before NVENC's EGLImage import;
/// synthetic or driver FDs that report `backing_bytes == 0` pass through once geometry arithmetic
/// itself is valid.
#[must_use]
fn dmabuf_backing_size_is_valid(
    backing_bytes: u64,
    offset: u32,
    stride: u32,
    width: u32,
    height: u32,
) -> bool {
    if width == 0 || height == 0 || stride == 0 {
        return false;
    }
    let Some(row_bytes) = u64::from(width).checked_mul(4) else {
        return false;
    };
    if u64::from(stride) < row_bytes {
        return false;
    }
    let Some(body_bytes) = u64::from(stride).checked_mul(u64::from(height - 1)) else {
        return false;
    };
    let Some(needed) = u64::from(offset)
        .checked_add(body_bytes)
        .and_then(|v| v.checked_add(row_bytes))
    else {
        return false;
    };
    backing_bytes == 0 || backing_bytes >= needed
}

/// Choose a concrete DRM modifier during PipeWire `SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED`:
/// prefer a non-linear GPU-native tiled modifier supported by EGL, then linear (`0`), then any
/// intersecting modifier.
#[must_use]
fn select_fixated_modifier(offered: &[u64], supported: &[u64]) -> Option<u64> {
    let is_ok =
        |m: u64| m != DRM_FORMAT_MOD_INVALID && (supported.is_empty() || supported.contains(&m));
    offered
        .iter()
        .copied()
        .find(|&m| m != DRM_FORMAT_MOD_LINEAR && is_ok(m))
        .or_else(|| {
            offered
                .iter()
                .copied()
                .find(|&m| m == DRM_FORMAT_MOD_LINEAR && is_ok(m))
        })
        .or_else(|| offered.iter().copied().find(|&m| is_ok(m)))
}

/// Clamp raw `SPA_META_VideoDamage` `(x, y, w, h)` regions to `[0..width, 0..height]`, dropping
/// empty or out-of-frame regions and capping output to [`MAX_DAMAGE_RECTS`].
#[must_use]
fn clamp_damage_rects(raw: &[(i32, i32, u32, u32)], width: u16, height: u16) -> Vec<DamageRect> {
    let fw = i64::from(width);
    let fh = i64::from(height);
    if fw == 0 || fh == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(raw.len().min(MAX_DAMAGE_RECTS));
    for &(rx, ry, rw, rh) in raw {
        if out.len() >= MAX_DAMAGE_RECTS {
            break;
        }
        if rw == 0 || rh == 0 {
            continue;
        }
        let x0 = i64::from(rx).clamp(0, fw);
        let y0 = i64::from(ry).clamp(0, fh);
        let x1 = i64::from(rx).saturating_add(i64::from(rw)).clamp(0, fw);
        let y1 = i64::from(ry).saturating_add(i64::from(rh)).clamp(0, fh);
        let cw = x1 - x0;
        let ch = y1 - y0;
        if cw > 0 && ch > 0 {
            out.push(DamageRect {
                x: x0 as u16,
                y: y0 as u16,
                width: cw as u16,
                height: ch as u16,
            });
        }
    }
    out
}

/// Duplicate a PipeWire DMA-BUF descriptor with `FD_CLOEXEC` and query its unique kernel
/// `(st_dev, st_ino, backing_bytes)` identity via `fstat(2)`.
fn dup_dmabuf_fd_with_identity(raw_fd: i32) -> Option<(OwnedFd, u64, u64, u64)> {
    if raw_fd < 0 {
        return None;
    }
    // SAFETY: `F_DUPFD_CLOEXEC` atomically duplicates `raw_fd` with `FD_CLOEXEC` set.
    let dup_fd = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return None;
    }
    // SAFETY: `dup_fd` is a freshly duplicated open descriptor exclusively owned here.
    let owned = unsafe { OwnedFd::from_raw_fd(dup_fd) };
    // SAFETY: `libc::stat` is a plain C struct safe to zero-initialize before `fstat(2)`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dup_fd` is owned and open for the duration of this call.
    if unsafe { libc::fstat(dup_fd, &raw mut st) } != 0 {
        return None;
    }
    Some((owned, st.st_dev, st.st_ino, st.st_size.max(0) as u64))
}

/// Extract `SPA_META_VideoDamage` raw rectangles from one PipeWire buffer.
///
/// Returns `None` if the buffer does not carry `SPA_META_VideoDamage` metadata OR carries more
/// than [`MAX_DAMAGE_RECTS`] regions (signaling full-frame / pure Spatial AQ rather than a
/// truncated partial subset that would misclassify dropped regions as static).
fn extract_raw_damage_rects(buffer: &pw::buffer::Buffer<'_>) -> Option<Vec<(i32, i32, u32, u32)>> {
    let meta = buffer.find_meta::<MetaVideoDamage>()?;
    let mut rects = Vec::new();
    for r in meta.iter() {
        if rects.len() >= MAX_DAMAGE_RECTS {
            return None;
        }
        rects.push((
            r.position().x,
            r.position().y,
            r.size().width,
            r.size().height,
        ));
    }
    Some(rects)
}

/// Parse the offered `SPA_FORMAT_VIDEO_modifier` values from a PipeWire `ParamType::Format` pod
/// when `SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED` is set.
fn parse_offered_modifiers(param: &Pod) -> Vec<u64> {
    let mut mods = Vec::new();
    let Ok((_, spa::pod::Value::Object(obj))) =
        spa::pod::deserialize::PodDeserializer::deserialize_any_from(param.as_bytes())
    else {
        return mods;
    };
    for prop in &obj.properties {
        if prop.key != spa::param::format::FormatProperties::VideoModifier.as_raw() {
            continue;
        }
        match &prop.value {
            spa::pod::Value::Long(v) => {
                let u = *v as u64;
                if !mods.contains(&u) {
                    mods.push(u);
                }
            }
            spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(ch)) => match &ch.1 {
                spa::utils::ChoiceEnum::Enum {
                    default,
                    alternatives,
                } => {
                    let d = *default as u64;
                    if !mods.contains(&d) {
                        mods.push(d);
                    }
                    for &a in alternatives {
                        let u = a as u64;
                        if !mods.contains(&u) {
                            mods.push(u);
                        }
                    }
                }
                spa::utils::ChoiceEnum::None(v) => {
                    let u = *v as u64;
                    if !mods.contains(&u) {
                        mods.push(u);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    mods
}

/// Result of draining all queued buffers from one PipeWire `.process()` callback.
struct DrainSelection<B, C> {
    newest_pixel_buf: Option<B>,
    latest_cursor: Option<C>,
    /// Union of clamped damage rects across every valid pixel buffer drained in this callback
    /// (`None` if any valid drained buffer lacked `SPA_META_VideoDamage`, signaling full-frame).
    merged_damage: Option<Vec<DamageRect>>,
}

/// Inspect EVERY queued buffer in arrival order:
/// - Extract cursor metadata from every buffer so a trailing pixel buffer never drops an earlier
///   cursor-shape update.
/// - Keep strictly the newest buffer carrying valid, non-empty, non-corrupted pixel data so a
///   trailing cursor-only (`SPA_CHUNK_FLAG_EMPTY`) or corrupted (`SPA_CHUNK_FLAG_CORRUPTED`)
///   buffer never discards an earlier valid hover pixel frame.
/// - Union `SPA_META_VideoDamage` rectangles across every valid pixel buffer drained so skipping
///   an intermediate frame never loses its damaged regions.
fn select_newest_pixel_and_cursor<B, C>(
    mut next_buf: impl FnMut() -> Option<B>,
    mut extract_cursor: impl FnMut(&B) -> Option<C>,
    mut extract_damage: impl FnMut(&B) -> Option<Vec<DamageRect>>,
    mut has_valid_pixels: impl FnMut(&mut B) -> bool,
) -> DrainSelection<B, C> {
    let mut newest_pixel_buf = None;
    let mut latest_cursor = None;
    let mut merged_damage: Option<Vec<DamageRect>> = Some(Vec::new());
    while let Some(mut buf) = next_buf() {
        if let Some(cursor) = extract_cursor(&buf) {
            latest_cursor = Some(cursor);
        }
        if has_valid_pixels(&mut buf) {
            let mut overflowed = false;
            match (merged_damage.as_mut(), extract_damage(&buf)) {
                (Some(acc), Some(rects)) => {
                    for r in rects {
                        if !acc.contains(&r) {
                            if acc.len() >= MAX_DAMAGE_RECTS {
                                overflowed = true;
                                break;
                            }
                            acc.push(r);
                        }
                    }
                }
                _ => {
                    overflowed = true;
                }
            }
            if overflowed {
                merged_damage = None;
            }
            newest_pixel_buf = Some(buf);
        }
    }
    DrainSelection {
        newest_pixel_buf,
        latest_cursor,
        merged_damage,
    }
}

fn buffer_has_valid_pixels(
    buffer: &mut pw::buffer::Buffer<'_>,
    fmt: VideoFormat,
    w: u32,
    h: u32,
) -> bool {
    if w == 0 || h == 0 || w > u32::from(u16::MAX) || h > u32::from(u16::MAX) {
        return false;
    }
    let datas = buffer.datas_mut();
    if datas.is_empty() {
        return false;
    }
    if datas[0].type_() == DataType::DmaBuf {
        if datas.len() != 1 || video_format_to_drm_fourcc(fmt).is_none() {
            return false;
        }
        let d0 = &datas[0];
        let chunk = d0.chunk();
        return dmabuf_chunk_is_valid(
            chunk.flags().bits(),
            d0.fd(),
            chunk.offset(),
            chunk.size(),
            chunk.stride(),
            w,
        );
    }
    if fmt == VideoFormat::NV12 {
        return nv12_datas_valid(datas, w as u16, h as u16);
    }
    if !matches!(
        fmt,
        VideoFormat::BGRA | VideoFormat::BGRx | VideoFormat::RGBA | VideoFormat::RGBx
    ) {
        return false;
    }
    let d0 = &mut datas[0];
    let chunk = d0.chunk();
    let flags_bits = chunk.flags().bits();
    let offset = chunk.offset();
    let size = chunk.size();
    let stride = chunk.stride().max(0) as u32;
    let Some(raw_slice) = d0.data() else {
        return false;
    };
    let row_bytes = w * 4;
    let eff_stride = stride.max(row_bytes);
    let needed = (eff_stride as usize)
        .saturating_mul((h as usize).saturating_sub(1))
        .saturating_add(row_bytes as usize);
    chunk_has_valid_pixels(flags_bits, offset, size, raw_slice.len(), needed)
}

fn nv12_datas_valid(datas: &mut [spa::buffer::Data], w: u16, h: u16) -> bool {
    let w_usize = usize::from(w);
    let h_usize = usize::from(h);
    let uv_row_bytes = w_usize.div_ceil(2) * 2;
    let uv_rows = (h_usize / 2).max(1);
    if datas.len() >= 2 {
        let y_ok = {
            let d = &mut datas[0];
            let c = d.chunk();
            let flags = c.flags().bits();
            let off = c.offset();
            let sz = c.size();
            let st = (c.stride().max(0) as usize).max(w_usize);
            let min_bytes = st.saturating_mul(h_usize.saturating_sub(1)) + w_usize;
            d.data()
                .is_some_and(|s| chunk_has_valid_pixels(flags, off, sz, s.len(), min_bytes))
        };
        if !y_ok {
            return false;
        }
        let d = &mut datas[1];
        let c = d.chunk();
        let flags = c.flags().bits();
        let off = c.offset();
        let sz = c.size();
        let st = (c.stride().max(0) as usize).max(uv_row_bytes);
        let min_bytes = st.saturating_mul(uv_rows.saturating_sub(1)) + uv_row_bytes;
        d.data()
            .is_some_and(|s| chunk_has_valid_pixels(flags, off, sz, s.len(), min_bytes))
    } else {
        let d = &mut datas[0];
        let c = d.chunk();
        let flags = c.flags().bits();
        let off = c.offset();
        let sz = c.size();
        let st = (c.stride().max(0) as usize).max(uv_row_bytes);
        let min_bytes = st.saturating_mul(h_usize) + st.saturating_mul(uv_rows);
        d.data()
            .is_some_and(|s| chunk_has_valid_pixels(flags, off, sz, s.len(), min_bytes))
    }
}

/// One PipeWire ScreenCast node to capture inside the shared capture loop.
pub struct PwStreamTarget {
    pub node_id: u32,
    pub initial_size: (u32, u32),
    pub mailbox: Arc<FrameMailbox>,
}

enum PwCmd {
    Resize { idx: usize, width: u16, height: u16 },
    Disconnect { idx: usize },
    Stop,
}

/// Handle to a running shared PipeWire multi-monitor capture thread.
pub struct PwCaptureHandle {
    cmd_tx: pw::channel::Sender<PwCmd>,
    join: Option<thread::JoinHandle<()>>,
}

impl PwCaptureHandle {
    /// Request PipeWire format renegotiation on monitor `idx` (for KDE `VIRTUAL` outputs).
    pub fn request_resize(&self, idx: usize, width: u16, height: u16) {
        let _ = self.cmd_tx.send(PwCmd::Resize { idx, width, height });
    }

    /// Stop capturing monitor `idx` while keeping sibling monitors streaming.
    pub fn disconnect_stream(&self, idx: usize) {
        let _ = self.cmd_tx.send(PwCmd::Disconnect { idx });
    }

    /// Stop the PipeWire mainloop and wait for the capture thread to exit cleanly.
    pub fn stop(mut self) {
        let _ = self.cmd_tx.send(PwCmd::Stop);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for PwCaptureHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(PwCmd::Stop);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// PipeWire format negotiation phase for one monitor stream, preventing modifier-fixation loops
/// while ensuring post-`Ready` format teardowns (e.g. output mode switch or hotplug) re-advertise
/// the full unfixated DMA-BUF modifier list instead of staying pinned to one stale modifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormatNegotiationState {
    Negotiating,
    Fixating,
    Ready,
}

impl FormatNegotiationState {
    fn on_fixate_sent(&mut self) {
        *self = Self::Fixating;
    }

    fn on_format_ready(&mut self) {
        *self = Self::Ready;
    }

    /// Handle `param_changed(Format, None)`. Returns `true` iff the stream should re-advertise the
    /// full unfixated DMA-BUF modifier list + MemFd fallback.
    fn on_format_cleared(
        &mut self,
        stream_active: bool,
        had_fixated_dmabuf: bool,
        has_egl_modifiers: bool,
        resize_in_flight: bool,
    ) -> bool {
        if resize_in_flight {
            *self = Self::Negotiating;
            return false;
        }
        match *self {
            Self::Fixating => false,
            Self::Ready if stream_active && had_fixated_dmabuf && has_egl_modifiers => {
                *self = Self::Negotiating;
                true
            }
            Self::Negotiating | Self::Ready => {
                *self = Self::Negotiating;
                false
            }
        }
    }
}

/// Build PipeWire stream properties for ScreenCast video capture.
///
/// Sets `node.dont-reconnect = "true"` so WirePlumber never auto-relinks a dropped monitor
/// ScreenCast stream onto an unrelated webcam node (preventing fatal `"no more input formats"`).
#[must_use]
fn build_screencast_stream_props() -> pw::properties::PropertiesBox {
    properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "ScreenCast",
        *pw::keys::NODE_DONT_RECONNECT => "true",
    }
}

/// Decide whether a PipeWire `state_changed` transition represents an unexpected upstream
/// disconnect (e.g., monitor disappeared while `node.dont-reconnect = "true"` prevents
/// WirePlumber from relinking onto another node) that must close the monitor mailbox cleanly
/// instead of leaving a frameless hung session.
#[must_use]
fn should_close_on_unexpected_unconnected(
    old: &pw::stream::StreamState,
    new: &pw::stream::StreamState,
    local_disconnect: bool,
    mailbox_closed: bool,
) -> bool {
    !local_disconnect
        && !mailbox_closed
        && matches!(new, pw::stream::StreamState::Unconnected)
        && matches!(
            old,
            pw::stream::StreamState::Connecting
                | pw::stream::StreamState::Paused
                | pw::stream::StreamState::Streaming
        )
}

struct StreamState {
    idx: usize,
    format: spa::param::video::VideoInfoRaw,
    has_format: bool,
    has_modifier: bool,
    stream_active: bool,
    negotiation: FormatNegotiationState,
    resize_pending: Arc<AtomicBool>,
    local_disconnect: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    preferred_size: (u32, u32),
    target_fps: u16,
    egl_modifiers: Vec<u64>,
    dmabuf_size_mismatch_drops: u64,
    /// The pointer, shared by every monitor's stream on this thread.
    cursor: Rc<RefCell<DeskCursor>>,
    /// Every monitor's mailbox; this stream's is `mailboxes[idx]`.
    mailboxes: Rc<[Arc<FrameMailbox>]>,
    mailbox: Arc<FrameMailbox>,
}

/// Spawn one PipeWire capture thread handling `1..N` monitor nodes over `pw_fd`.
///
/// # Errors
/// Returns an error if the thread fails to spawn.
pub fn spawn_pipewire_multi_capture(
    pw_fd: OwnedFd,
    targets: Vec<PwStreamTarget>,
    target_fps: u16,
) -> Result<PwCaptureHandle, String> {
    pw::init();
    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCmd>();

    let join = thread::Builder::new()
        .name("g3d-desk-pw-cap".to_owned())
        .spawn(move || {
            let mailboxes: Vec<Arc<FrameMailbox>> =
                targets.iter().map(|t| Arc::clone(&t.mailbox)).collect();
            if let Err(err) = run_pw_loop(pw_fd, targets, target_fps, cmd_rx) {
                log::warn!("g3d-desk PipeWire capture ended with error: {err}");
                for mb in &mailboxes {
                    mb.close_with_error(format!("PipeWire capture error: {err}"));
                }
            }
            for mb in mailboxes {
                mb.close();
            }
        })
        .map_err(|e| format!("spawn PipeWire capture thread: {e}"))?;

    Ok(PwCaptureHandle {
        cmd_tx,
        join: Some(join),
    })
}

fn run_pw_loop(
    pw_fd: OwnedFd,
    targets: Vec<PwStreamTarget>,
    target_fps: u16,
    cmd_rx: pw::channel::Receiver<PwCmd>,
) -> Result<(), String> {
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("MainLoop: {e}"))?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("Context: {e}"))?;
    let core = context
        .connect_fd_rc(pw_fd, None)
        .map_err(|e| format!("connect_fd_rc: {e}"))?;

    let mut streams = Vec::with_capacity(targets.len());
    let mut resize_flags = Vec::with_capacity(targets.len());
    let mut disconnect_flags = Vec::with_capacity(targets.len());
    let mut listeners = Vec::with_capacity(targets.len());
    let stopping = Arc::new(AtomicBool::new(false));
    let dmabuf_disabled =
        std::env::var_os("G3D_DESK_DISABLE_DMABUF").is_some_and(|v| !v.is_empty() && v != "0");
    let egl_modifiers = if dmabuf_disabled {
        log::info!("g3d-desk PipeWire: DMA-BUF disabled via G3D_DESK_DISABLE_DMABUF");
        Vec::new()
    } else {
        let mods = query_dmabuf_egl_modifiers(DRM_FORMAT_ARGB8888);
        if mods.is_empty() {
            log::info!("g3d-desk PipeWire: no NVIDIA EGL DMA-BUF modifiers available; using MemFd");
        } else {
            log::info!(
                "g3d-desk PipeWire: advertising {} NVIDIA EGL DMA-BUF modifiers (primary=0x{:016x})",
                mods.len(),
                mods[0],
            );
        }
        mods
    };

    let cursor = Rc::new(RefCell::new(DeskCursor::new(targets.len())));
    let mailboxes: Rc<[Arc<FrameMailbox>]> =
        targets.iter().map(|t| Arc::clone(&t.mailbox)).collect();
    for (idx, target) in targets.into_iter().enumerate() {
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            &format!("g3d-desk-mon-{idx}"),
            build_screencast_stream_props(),
        )
        .map_err(|e| format!("StreamRc::new({idx}): {e}"))?;

        let resize_pending = Arc::new(AtomicBool::new(false));
        let local_disconnect = Arc::new(AtomicBool::new(false));
        let state = StreamState {
            idx,
            format: spa::param::video::VideoInfoRaw::default(),
            has_format: false,
            has_modifier: false,
            stream_active: false,
            negotiation: FormatNegotiationState::Negotiating,
            resize_pending: Arc::clone(&resize_pending),
            local_disconnect: Arc::clone(&local_disconnect),
            stopping: Arc::clone(&stopping),
            preferred_size: target.initial_size,
            target_fps,
            egl_modifiers: egl_modifiers.clone(),
            dmabuf_size_mismatch_drops: 0,
            cursor: Rc::clone(&cursor),
            mailboxes: Rc::clone(&mailboxes),
            mailbox: target.mailbox,
        };

        let listener = stream
            .add_local_listener_with_user_data(state)
            .state_changed(move |_, st, old, new| {
                log::info!("g3d-desk PipeWire mon[{}]: {old:?} -> {new:?}", st.idx);
                st.stream_active = !matches!(
                    new,
                    pw::stream::StreamState::Unconnected | pw::stream::StreamState::Error(_)
                );
                let local_disc = st.local_disconnect.load(Ordering::Acquire)
                    || st.stopping.load(Ordering::Acquire);
                if let pw::stream::StreamState::Error(msg) = new {
                    log::warn!("g3d-desk PipeWire mon[{}] error: {msg}", st.idx);
                    st.mailbox.close_with_error(format!(
                        "PipeWire capture error (monitor {}): {msg}",
                        st.idx
                    ));
                    tell(&st.mailboxes, st.cursor.borrow_mut().stream_ended(st.idx));
                } else if should_close_on_unexpected_unconnected(
                    &old,
                    &new,
                    local_disc,
                    st.mailbox.is_closed(),
                ) {
                    log::warn!(
                        "g3d-desk PipeWire mon[{}] unexpectedly disconnected ({old:?} -> {new:?}); closing stream",
                        st.idx
                    );
                    st.mailbox.close_with_error(format!(
                        "PipeWire capture stream disconnected (monitor {})",
                        st.idx
                    ));
                    tell(&st.mailboxes, st.cursor.borrow_mut().stream_ended(st.idx));
                }
            })
            .param_changed(|stream, st, id, param| {
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Some(param) = param else {
                    let had_fixated_dmabuf = st.has_format && st.has_modifier;
                    st.has_format = false;
                    st.has_modifier = false;
                    let resize_in_flight = st.resize_pending.swap(false, Ordering::AcqRel);
                    let active = st.stream_active && !st.mailbox.is_closed();
                    if st.negotiation.on_format_cleared(
                        active,
                        had_fixated_dmabuf,
                        !st.egl_modifiers.is_empty(),
                        resize_in_flight,
                    ) {
                        let (pw_w, pw_h) = st.preferred_size;
                        let db_bytes = build_dmabuf_enum_format_pod(
                            pw_w,
                            pw_h,
                            st.target_fps,
                            &st.egl_modifiers,
                        );
                        let fallback_bytes = build_format_pod(pw_w, pw_h, st.target_fps);
                        if let (Some(p0), Some(p1)) =
                            (Pod::from_bytes(&db_bytes), Pod::from_bytes(&fallback_bytes))
                        {
                            let mut p = [p0, p1];
                            log::info!(
                                "g3d-desk PipeWire mon[{}] format cleared; re-advertising {} DMA-BUF modifiers + MemFd",
                                st.idx,
                                st.egl_modifiers.len(),
                            );
                            if let Err(err) = stream.update_params(&mut p) {
                                log::warn!(
                                    "g3d-desk PipeWire mon[{}] format re-advertisement failed: {err}",
                                    st.idx
                                );
                            }
                        }
                    }
                    return;
                };
                st.resize_pending.store(false, Ordering::Release);
                let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param)
                else {
                    return;
                };
                if media_type != spa::param::format::MediaType::Video
                    || media_subtype != spa::param::format::MediaSubtype::Raw
                {
                    return;
                }
                let mut parsed = spa::param::video::VideoInfoRaw::default();
                if parsed.parse(param).is_err() {
                    return;
                }
                let raw_flags = parsed.as_raw().flags;
                let has_mod = (raw_flags & spa::sys::SPA_VIDEO_FLAG_MODIFIER) != 0;
                let need_fixate =
                    (raw_flags & spa::sys::SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED) != 0;

                if need_fixate {
                    // Clear active format state until fixation completes so any trailing
                    // pre-resize buffer in `.process()` is never tagged with unfixated geometry.
                    st.has_format = false;
                    st.has_modifier = false;
                    let offered = parse_offered_modifiers(param);
                    let fix_w = if parsed.size().width > 0 {
                        parsed.size().width
                    } else {
                        st.preferred_size.0
                    };
                    let fix_h = if parsed.size().height > 0 {
                        parsed.size().height
                    } else {
                        st.preferred_size.1
                    };
                    st.preferred_size = (fix_w, fix_h);
                    let fallback_pod = build_format_pod(fix_w, fix_h, st.target_fps);
                    if let Some(chosen) = select_fixated_modifier(&offered, &st.egl_modifiers) {
                        log::info!(
                            "g3d-desk PipeWire mon[{}] fixating DMA-BUF modifier 0x{:016x} at {}x{} (from {} offered)",
                            st.idx,
                            chosen,
                            fix_w,
                            fix_h,
                            offered.len(),
                        );
                        let fix_pod = build_fixated_dmabuf_format_pod(
                            parsed.format(),
                            chosen,
                            fix_w,
                            fix_h,
                            st.target_fps,
                        );
                        if let (Some(p0), Some(p1)) =
                            (Pod::from_bytes(&fix_pod), Pod::from_bytes(&fallback_pod))
                        {
                            let mut p = [p0, p1];
                            st.negotiation.on_fixate_sent();
                            if let Err(err) = stream.update_params(&mut p) {
                                st.negotiation = FormatNegotiationState::Negotiating;
                                log::warn!(
                                    "g3d-desk PipeWire mon[{}] modifier fixation failed: {err}",
                                    st.idx
                                );
                            }
                            return;
                        }
                    } else if let Some(p0) = Pod::from_bytes(&fallback_pod) {
                        log::info!(
                            "g3d-desk PipeWire mon[{}] no intersecting DMA-BUF modifier; falling back to MemFd",
                            st.idx
                        );
                        let mut p = [p0];
                        st.negotiation.on_fixate_sent();
                        if stream.update_params(&mut p).is_err() {
                            st.negotiation = FormatNegotiationState::Negotiating;
                        }
                        return;
                    }
                }

                st.format = parsed;
                st.has_format = true;
                st.has_modifier = has_mod;
                st.dmabuf_size_mismatch_drops = 0;
                st.negotiation.on_format_ready();
                log::info!(
                    "g3d-desk PipeWire mon[{}] format: {:?} {}x{} @ {}/{} dmabuf={} mod=0x{:016x}",
                    st.idx,
                    st.format.format(),
                    st.format.size().width,
                    st.format.size().height,
                    st.format.framerate().num,
                    st.format.framerate().denom,
                    has_mod,
                    st.format.modifier(),
                );
                let buf_bytes = build_buffers_param_pod(has_mod);
                let dmg_bytes = build_video_damage_meta_pod();
                let cur_bytes = build_cursor_meta_pod();
                if let (Some(bp), Some(dp), Some(cp)) = (
                    Pod::from_bytes(&buf_bytes),
                    Pod::from_bytes(&dmg_bytes),
                    Pod::from_bytes(&cur_bytes),
                ) {
                    let mut p = [bp, dp, cp];
                    if let Err(err) = stream.update_params(&mut p) {
                        log::debug!(
                            "g3d-desk PipeWire mon[{}] buffers/meta negotiation: {err}",
                            st.idx
                        );
                    }
                }
            })
            .process(|stream, st| {
                let can_emit = st.has_format && !st.mailbox.is_closed();
                let w = st.format.size().width;
                let h = st.format.size().height;
                let fmt = st.format.format();
                let w_u16 = w.min(u32::from(u16::MAX)) as u16;
                let h_u16 = h.min(u32::from(u16::MAX)) as u16;
                // Inspect EVERY queued buffer in arrival order: capture cursor-shape metadata,
                // union VideoDamage rectangles across valid pixel frames, and retain strictly the
                // newest valid, non-empty, non-corrupted pixel buffer.
                let selection = select_newest_pixel_and_cursor(
                    || stream.dequeue_buffer(),
                    |buf| {
                        if !can_emit {
                            return None;
                        }
                        let told = st.cursor.borrow_mut().observe(st.idx, cursor_news(buf)?);
                        let mut own = None;
                        for (idx, msg) in told {
                            if idx == st.idx {
                                own = Some(msg);
                            } else {
                                st.mailboxes[idx].push_outbound_ctrl(msg);
                            }
                        }
                        own
                    },
                    |buf| {
                        if !can_emit {
                            return None;
                        }
                        extract_raw_damage_rects(buf)
                            .map(|raw| clamp_damage_rects(&raw, w_u16, h_u16))
                    },
                    |buf| can_emit && buffer_has_valid_pixels(buf, fmt, w, h),
                );
                if !can_emit {
                    return;
                }
                if let Some(cursor_msg) = selection.latest_cursor {
                    st.mailbox.push_outbound_ctrl(cursor_msg);
                }
                let Some(mut buffer) = selection.newest_pixel_buf else {
                    return;
                };
                if w == 0 || h == 0 || w > u32::from(u16::MAX) || h > u32::from(u16::MAX) {
                    return;
                }
                let pts_us = monotonic_clock_us();
                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }

                // Zero-copy single-plane DMA-BUF path: dup FD with FD_CLOEXEC + fstat inode
                // identity (zero CPU pixel copy!), forwarding clamped VideoDamage rects for NVENC
                // qpDeltaMap ROI.
                if datas.len() == 1 && datas[0].type_() == DataType::DmaBuf {
                    if let Some(drm_fourcc) = video_format_to_drm_fourcc(fmt) {
                        let d0 = &datas[0];
                        let chunk = d0.chunk();
                        let flags_bits = chunk.flags().bits();
                        let offset = chunk.offset();
                        let size = chunk.size();
                        let stride_i32 = chunk.stride();
                        let raw_fd = d0.fd();
                        if dmabuf_chunk_is_valid(flags_bits, raw_fd, offset, size, stride_i32, w) {
                            if let Some((owned_fd, dev_id, inode, backing_bytes)) =
                                dup_dmabuf_fd_with_identity(raw_fd)
                            {
                                if !dmabuf_backing_size_is_valid(
                                    backing_bytes,
                                    offset,
                                    stride_i32 as u32,
                                    w,
                                    h,
                                ) {
                                    st.dmabuf_size_mismatch_drops =
                                        st.dmabuf_size_mismatch_drops.saturating_add(1);
                                    if st.dmabuf_size_mismatch_drops == 1
                                        || st.dmabuf_size_mismatch_drops % 60 == 0
                                    {
                                        log::warn!(
                                            "g3d-desk PipeWire mon[{}]: dropping undersized DMA-BUF (backing={}B for {}x{} stride={} offset={}, drops={})",
                                            st.idx,
                                            backing_bytes,
                                            w,
                                            h,
                                            stride_i32,
                                            offset,
                                            st.dmabuf_size_mismatch_drops,
                                        );
                                    }
                                    return;
                                }
                                let drm_modifier = if st.has_modifier {
                                    st.format.modifier()
                                } else {
                                    DRM_FORMAT_MOD_INVALID
                                };
                                st.mailbox.push_frame(MediaFrameInput::DmaBuf(
                                    LinuxDmaBufFrame {
                                        width: w as u16,
                                        height: h as u16,
                                        drm_fourcc,
                                        drm_modifier,
                                        offset,
                                        stride: stride_i32 as u32,
                                        pts_us,
                                        dev_id,
                                        inode,
                                        fd: Arc::new(owned_fd),
                                        damage_rects: selection
                                            .merged_damage
                                            .unwrap_or_default(),
                                        on_release: None,
                                    },
                                ));
                                return;
                            }
                        }
                    }
                    // Fall through to mapped MemFd/MemPtr if `d0.data()` happens to be mapped.
                }

                if fmt == VideoFormat::NV12 {
                    if let Some(frame) = extract_nv12(datas, w as u16, h as u16, pts_us) {
                        st.mailbox.push_frame(frame);
                    }
                    return;
                }

                let d0 = &mut datas[0];
                let chunk = d0.chunk();
                let flags_bits = chunk.flags().bits();
                let offset_u32 = chunk.offset();
                let size_u32 = chunk.size();
                let stride = chunk.stride().max(0) as u32;
                let Some(raw_slice) = d0.data() else {
                    return;
                };
                let row_bytes = w * 4;
                let eff_stride = if stride >= row_bytes {
                    stride
                } else {
                    row_bytes
                };
                let needed = (eff_stride as usize)
                    .saturating_mul((h as usize).saturating_sub(1))
                    .saturating_add(row_bytes as usize);
                if !chunk_has_valid_pixels(
                    flags_bits,
                    offset_u32,
                    size_u32,
                    raw_slice.len(),
                    needed,
                ) {
                    return;
                }
                let offset = offset_u32 as usize;
                let size = size_u32 as usize;
                let bytes = &raw_slice[offset..offset + size];

                match fmt {
                    VideoFormat::BGRA | VideoFormat::BGRx => {
                        st.mailbox.push_frame(MediaFrameInput::BgraCpu {
                            width: w as u16,
                            height: h as u16,
                            stride: eff_stride,
                            pts_us,
                            data: bytes[..needed].to_vec(),
                        });
                    }
                    VideoFormat::RGBA | VideoFormat::RGBx => {
                        if let Ok(mut out) = bgra_to_rgba(bytes, w as u16, h as u16, eff_stride) {
                            for px in out.as_chunks_mut::<4>().0 {
                                px[3] = 255;
                            }
                            st.mailbox.push_frame(MediaFrameInput::BgraCpu {
                                width: w as u16,
                                height: h as u16,
                                stride: row_bytes,
                                pts_us,
                                data: out,
                            });
                        }
                    }
                    _ => {}
                }
            })
            .register()
            .map_err(|e| format!("stream listener register({idx}): {e}"))?;

        let fallback_pod =
            build_format_pod(target.initial_size.0, target.initial_size.1, target_fps);
        let dmabuf_pod = (!egl_modifiers.is_empty()).then(|| {
            build_dmabuf_enum_format_pod(
                target.initial_size.0,
                target.initial_size.1,
                target_fps,
                &egl_modifiers,
            )
        });
        let connect_res = if let Some(ref db_bytes) = dmabuf_pod {
            let mut params = [
                Pod::from_bytes(db_bytes)
                    .ok_or_else(|| "invalid PipeWire DMA-BUF format pod".to_owned())?,
                Pod::from_bytes(&fallback_pod)
                    .ok_or_else(|| "invalid PipeWire fallback format pod".to_owned())?,
            ];
            stream.connect(
                spa::utils::Direction::Input,
                Some(target.node_id),
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
        } else {
            let mut params = [Pod::from_bytes(&fallback_pod)
                .ok_or_else(|| "invalid PipeWire format pod".to_owned())?];
            stream.connect(
                spa::utils::Direction::Input,
                Some(target.node_id),
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
        };
        connect_res
            .map_err(|e| format!("PipeWire stream.connect(node={}): {e}", target.node_id))?;

        streams.push(stream);
        resize_flags.push(resize_pending);
        disconnect_flags.push(local_disconnect);
        listeners.push(listener);
    }

    let ml_cmd = mainloop.clone();
    let streams_cmd = streams.clone();
    let resize_flags_cmd = resize_flags;
    let disconnect_flags_cmd = disconnect_flags;
    let stopping_cmd = Arc::clone(&stopping);
    let egl_mods_cmd = egl_modifiers;
    let _cmd_attach = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCmd::Stop => {
            stopping_cmd.store(true, Ordering::Release);
            ml_cmd.quit();
        }
        PwCmd::Disconnect { idx } => {
            if let Some(flag) = disconnect_flags_cmd.get(idx) {
                flag.store(true, Ordering::Release);
            }
            if let Some(stream) = streams_cmd.get(idx) {
                let _ = stream.disconnect();
                tell(&mailboxes, cursor.borrow_mut().stream_ended(idx));
            }
        }
        PwCmd::Resize { idx, width, height } => {
            if let Some(stream) = streams_cmd.get(idx) {
                if let Some(flag) = resize_flags_cmd.get(idx) {
                    flag.store(true, Ordering::Release);
                }
                let fallback_bytes =
                    build_format_pod(u32::from(width), u32::from(height), target_fps);
                let res = if !egl_mods_cmd.is_empty() {
                    let db_bytes = build_dmabuf_enum_format_pod(
                        u32::from(width),
                        u32::from(height),
                        target_fps,
                        &egl_mods_cmd,
                    );
                    if let (Some(p0), Some(p1)) =
                        (Pod::from_bytes(&db_bytes), Pod::from_bytes(&fallback_bytes))
                    {
                        let mut p = [p0, p1];
                        stream.update_params(&mut p)
                    } else {
                        Ok(())
                    }
                } else if let Some(pod) = Pod::from_bytes(&fallback_bytes) {
                    let mut p = [pod];
                    stream.update_params(&mut p)
                } else {
                    Ok(())
                };
                if let Err(err) = res {
                    if let Some(flag) = resize_flags_cmd.get(idx) {
                        flag.store(false, Ordering::Release);
                    }
                    log::warn!(
                        "g3d-desk PipeWire mon[{idx}] resize to {width}x{height} failed: {err}"
                    );
                }
            }
        }
    });

    mainloop.run();
    drop(listeners);
    drop(streams);
    Ok(())
}

fn extract_nv12(
    datas: &mut [spa::buffer::Data],
    w: u16,
    h: u16,
    pts_us: u64,
) -> Option<MediaFrameInput> {
    let w_usize = usize::from(w);
    let h_usize = usize::from(h);
    let uv_row_bytes = w_usize.div_ceil(2) * 2;
    let uv_rows = (h_usize / 2).max(1);
    if datas.len() >= 2 {
        let (y_stride, y_plane) = {
            let d = &mut datas[0];
            let c = d.chunk();
            let flags = c.flags().bits();
            let off_u32 = c.offset();
            let sz_u32 = c.size();
            let st = (c.stride().max(0) as usize).max(w_usize);
            let min_bytes = st * h_usize.saturating_sub(1) + w_usize;
            let slice = d.data()?;
            if !chunk_has_valid_pixels(flags, off_u32, sz_u32, slice.len(), min_bytes) {
                return None;
            }
            let off = off_u32 as usize;
            let sz = sz_u32 as usize;
            (st as u32, slice[off..off + sz].to_vec())
        };
        let (uv_stride, uv_plane) = {
            let d = &mut datas[1];
            let c = d.chunk();
            let flags = c.flags().bits();
            let off_u32 = c.offset();
            let sz_u32 = c.size();
            let st = (c.stride().max(0) as usize).max(uv_row_bytes);
            let min_bytes = st * uv_rows.saturating_sub(1) + uv_row_bytes;
            let slice = d.data()?;
            if !chunk_has_valid_pixels(flags, off_u32, sz_u32, slice.len(), min_bytes) {
                return None;
            }
            let off = off_u32 as usize;
            let sz = sz_u32 as usize;
            (st as u32, slice[off..off + sz].to_vec())
        };
        Some(MediaFrameInput::Nv12Cpu {
            width: w,
            height: h,
            y_stride,
            uv_stride,
            color_info: MediaColorInfo::Bt709Limited,
            pts_us,
            y_plane,
            uv_plane,
        })
    } else {
        let d = &mut datas[0];
        let c = d.chunk();
        let flags = c.flags().bits();
        let off_u32 = c.offset();
        let sz_u32 = c.size();
        let st = (c.stride().max(0) as usize).max(uv_row_bytes);
        let slice = d.data()?;
        let y_bytes = st * h_usize;
        let uv_bytes = st * uv_rows;
        if !chunk_has_valid_pixels(flags, off_u32, sz_u32, slice.len(), y_bytes + uv_bytes) {
            return None;
        }
        let off = off_u32 as usize;
        let sz = sz_u32 as usize;
        let body = &slice[off..off + sz];
        Some(MediaFrameInput::Nv12Cpu {
            width: w,
            height: h,
            y_stride: st as u32,
            uv_stride: st as u32,
            color_info: MediaColorInfo::Bt709Limited,
            pts_us,
            y_plane: body[..y_bytes].to_vec(),
            uv_plane: body[y_bytes..y_bytes + uv_bytes].to_vec(),
        })
    }
}

fn build_format_pod(preferred_w: u32, preferred_h: u32, target_fps: u16) -> Vec<u8> {
    let w = preferred_w.clamp(320, 7680);
    let h = preferred_h.clamp(240, 4320);
    let fps = u32::from(target_fps.clamp(1, 240));
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRA,
            VideoFormat::BGRA,
            VideoFormat::BGRx,
            VideoFormat::NV12,
            VideoFormat::RGBA,
            VideoFormat::RGBx,
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle {
                width: w,
                height: h
            },
            spa::utils::Rectangle {
                width: 320,
                height: 240
            },
            spa::utils::Rectangle {
                width: 7680,
                height: 4320
            }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: fps, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 240, denom: 1 }
        ),
    );
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialize PipeWire format pod")
    .0
    .into_inner()
}

fn build_dmabuf_enum_format_pod(
    preferred_w: u32,
    preferred_h: u32,
    target_fps: u16,
    modifiers: &[u64],
) -> Vec<u8> {
    let w = preferred_w.clamp(320, 7680);
    let h = preferred_h.clamp(240, 4320);
    let fps = u32::from(target_fps.clamp(1, 240));
    let mod_alts: Vec<i64> = modifiers.iter().map(|&m| m as i64).collect();
    let default_mod = mod_alts.first().copied().unwrap_or(0);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
            spa::pod::Property {
                key: spa::param::format::FormatProperties::MediaType.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(
                    spa::param::format::MediaType::Video.as_raw(),
                )),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::MediaSubtype.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(
                    spa::param::format::MediaSubtype::Raw.as_raw(),
                )),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::VideoFormat.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Id(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Enum {
                        default: spa::utils::Id(VideoFormat::BGRA.as_raw()),
                        alternatives: vec![
                            spa::utils::Id(VideoFormat::BGRA.as_raw()),
                            spa::utils::Id(VideoFormat::BGRx.as_raw()),
                            spa::utils::Id(VideoFormat::RGBA.as_raw()),
                            spa::utils::Id(VideoFormat::RGBx.as_raw()),
                        ],
                    },
                ))),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::VideoModifier.as_raw(),
                flags: spa::pod::PropertyFlags::MANDATORY | spa::pod::PropertyFlags::DONT_FIXATE,
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Enum {
                        default: default_mod,
                        alternatives: mod_alts,
                    },
                ))),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::VideoSize.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Rectangle(
                    spa::utils::Choice(
                        spa::utils::ChoiceFlags::empty(),
                        spa::utils::ChoiceEnum::Range {
                            default: spa::utils::Rectangle {
                                width: w,
                                height: h,
                            },
                            min: spa::utils::Rectangle {
                                width: 320,
                                height: 240,
                            },
                            max: spa::utils::Rectangle {
                                width: 7680,
                                height: 4320,
                            },
                        },
                    ),
                )),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::VideoFramerate.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(
                    spa::utils::Choice(
                        spa::utils::ChoiceFlags::empty(),
                        spa::utils::ChoiceEnum::Range {
                            default: spa::utils::Fraction { num: fps, denom: 1 },
                            min: spa::utils::Fraction { num: 0, denom: 1 },
                            max: spa::utils::Fraction { num: 240, denom: 1 },
                        },
                    ),
                )),
            },
        ],
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialize PipeWire DMA-BUF format pod")
    .0
    .into_inner()
}

fn build_fixated_dmabuf_format_pod(
    fmt: VideoFormat,
    modifier: u64,
    preferred_w: u32,
    preferred_h: u32,
    target_fps: u16,
) -> Vec<u8> {
    let w = preferred_w.clamp(320, 7680);
    let h = preferred_h.clamp(240, 4320);
    let fps = u32::from(target_fps.clamp(1, 240));
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: vec![
            spa::pod::Property {
                key: spa::param::format::FormatProperties::MediaType.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(
                    spa::param::format::MediaType::Video.as_raw(),
                )),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::MediaSubtype.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(
                    spa::param::format::MediaSubtype::Raw.as_raw(),
                )),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::VideoFormat.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(fmt.as_raw())),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::VideoModifier.as_raw(),
                flags: spa::pod::PropertyFlags::MANDATORY,
                value: spa::pod::Value::Long(modifier as i64),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::VideoSize.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Rectangle(
                    spa::utils::Choice(
                        spa::utils::ChoiceFlags::empty(),
                        spa::utils::ChoiceEnum::Range {
                            default: spa::utils::Rectangle {
                                width: w,
                                height: h,
                            },
                            min: spa::utils::Rectangle {
                                width: 320,
                                height: 240,
                            },
                            max: spa::utils::Rectangle {
                                width: 7680,
                                height: 4320,
                            },
                        },
                    ),
                )),
            },
            spa::pod::Property {
                key: spa::param::format::FormatProperties::VideoFramerate.as_raw(),
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Fraction(
                    spa::utils::Choice(
                        spa::utils::ChoiceFlags::empty(),
                        spa::utils::ChoiceEnum::Range {
                            default: spa::utils::Fraction { num: fps, denom: 1 },
                            min: spa::utils::Fraction { num: 0, denom: 1 },
                            max: spa::utils::Fraction { num: 240, denom: 1 },
                        },
                    ),
                )),
            },
        ],
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialize PipeWire fixated DMA-BUF format pod")
    .0
    .into_inner()
}

fn build_buffers_param_pod(allow_dmabuf: bool) -> Vec<u8> {
    let data_types = if allow_dmabuf {
        (1 << spa::sys::SPA_DATA_DmaBuf)
            | (1 << spa::sys::SPA_DATA_MemFd)
            | (1 << spa::sys::SPA_DATA_MemPtr)
    } else {
        (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)
    };
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Int(data_types),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_BUFFERS_buffers,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: 4,
                        min: 2,
                        max: 8,
                    },
                ))),
            },
        ],
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialize PipeWire buffers param pod")
    .0
    .into_inner()
}

fn build_video_damage_meta_pod() -> Vec<u8> {
    let region_sz = std::mem::size_of::<spa::sys::spa_meta_region>() as i32;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_META_type,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_VideoDamage)),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_META_size,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range {
                        default: 16 * region_sz,
                        min: region_sz,
                        max: (MAX_DAMAGE_RECTS as i32) * region_sz,
                    },
                ))),
            },
        ],
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialize PipeWire VideoDamage meta pod")
    .0
    .into_inner()
}

fn build_cursor_meta_pod() -> Vec<u8> {
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_META_type,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_Cursor)),
            },
            spa::pod::Property {
                key: spa::sys::SPA_PARAM_META_size,
                flags: spa::pod::PropertyFlags::empty(),
                value: spa::pod::Value::Int(128 * 128 * 4 + 256),
            },
        ],
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serialize PipeWire cursor meta pod")
    .0
    .into_inner()
}

fn fnv1a_64(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in *part {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Send each monitor's viewer its message.
fn tell(mailboxes: &[Arc<FrameMailbox>], msgs: Vec<(usize, PairedControlMsg)>) {
    for (idx, msg) in msgs {
        mailboxes[idx].push_outbound_ctrl(msg);
    }
}

/// What `buffer` says about the pointer, if its stream reports one at all.
fn cursor_news(buffer: &pw::buffer::Buffer<'_>) -> Option<CursorNews> {
    let cursor = buffer.find_meta::<MetaCursor>()?;
    if !cursor.is_valid() {
        return Some(CursorNews::Away);
    }
    let Some(bm) = cursor.bitmap().filter(|bm| bm.is_valid()) else {
        return Some(CursorNews::Here);
    };
    if bm.size().width == 0 || bm.size().height == 0 {
        return Some(CursorNews::Away);
    }
    Some(cursor_shape(cursor, bm).map_or(CursorNews::Here, CursorNews::Shape))
}

/// The pointer's picture as a `CursorShape`; `None` for one too large or cut short.
fn cursor_shape(cursor: &MetaCursor, bm: &MetaBitmap) -> Option<PairedControlMsg> {
    let src_w = bm.size().width as usize;
    let src_h = bm.size().height as usize;
    if src_w > 256 || src_h > 256 {
        return None;
    }
    let raw = bm.bitmap_data()?;
    let stride = bm.stride().unsigned_abs() as usize;
    let row_bytes = src_w * 4;
    if stride < row_bytes || raw.len() < stride.saturating_mul(src_h.saturating_sub(1)) + row_bytes
    {
        return None;
    }

    let swap_rb = matches!(bm.format(), VideoFormat::BGRA | VideoFormat::BGRx);
    let rgba_full = if swap_rb {
        bgra_to_rgba(raw, src_w as u16, src_h as u16, stride as u32).ok()?
    } else {
        let mut out = vec![0u8; src_w * src_h * 4];
        for y in 0..src_h {
            let src_row = &raw[y * stride..y * stride + row_bytes];
            let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
            dst_row.copy_from_slice(src_row);
        }
        out
    };

    let hotspot = cursor.hotspot();
    // Clamp cursor to <= 64x64 so `CursorShape` JSON stays well under 24 KiB and fits every OS.
    let (out_w, out_h, out_hx, out_hy, out_rgba) = if src_w > 64 || src_h > 64 {
        let scale = (64.0 / src_w as f32).min(64.0 / src_h as f32);
        let nw = ((src_w as f32 * scale).round() as usize).clamp(1, 64);
        let nh = ((src_h as f32 * scale).round() as usize).clamp(1, 64);
        let mut scaled = vec![0u8; nw * nh * 4];
        for y in 0..nh {
            let sy = (y * src_h / nh).min(src_h - 1);
            for x in 0..nw {
                let sx = (x * src_w / nw).min(src_w - 1);
                let si = (sy * src_w + sx) * 4;
                let di = (y * nw + x) * 4;
                scaled[di..di + 4].copy_from_slice(&rgba_full[si..si + 4]);
            }
        }
        let hx = ((hotspot.x as f32 * scale).round() as i32).clamp(0, (nw as i32) - 1) as i16;
        let hy = ((hotspot.y as f32 * scale).round() as i32).clamp(0, (nh as i32) - 1) as i16;
        (nw as u16, nh as u16, hx, hy, scaled)
    } else {
        let hx = hotspot.x.clamp(0, (src_w as i32) - 1) as i16;
        let hy = hotspot.y.clamp(0, (src_h as i32) - 1) as i16;
        (src_w as u16, src_h as u16, hx, hy, rgba_full)
    };

    let hash = fnv1a_64(&[
        &out_w.to_le_bytes(),
        &out_h.to_le_bytes(),
        &out_hx.to_le_bytes(),
        &out_hy.to_le_bytes(),
        &out_rgba,
    ])
    .max(1);

    Some(PairedControlMsg::CursorShape {
        hash,
        width: out_w,
        height: out_h,
        hotspot_x: out_hx,
        hotspot_y: out_hy,
        rgba_b64: base64_encode(&out_rgba),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    #[test]
    fn chunk_validation_rejects_corrupted_empty_zero_and_truncated_chunks() {
        let ok_flags = spa::sys::SPA_CHUNK_FLAG_NONE as i32;
        let corrupted = spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32;
        let empty = spa::sys::SPA_CHUNK_FLAG_EMPTY as i32;

        assert!(chunk_has_valid_pixels(ok_flags, 0, 1024, 2048, 1024));
        assert!(!chunk_has_valid_pixels(corrupted, 0, 1024, 2048, 1024));
        assert!(!chunk_has_valid_pixels(empty, 0, 1024, 2048, 1024));
        assert!(!chunk_has_valid_pixels(
            corrupted | empty,
            0,
            1024,
            2048,
            1024
        ));
        assert!(!chunk_has_valid_pixels(ok_flags, 0, 0, 2048, 0));
        assert!(!chunk_has_valid_pixels(ok_flags, 0, 512, 2048, 1024));
        assert!(!chunk_has_valid_pixels(ok_flags, 1536, 1024, 2048, 1024));
        assert!(!chunk_has_valid_pixels(ok_flags, u32::MAX, 16, 2048, 16));
    }

    #[test]
    fn multi_buffer_drain_keeps_cursor_updates_and_last_valid_pixel_frame() {
        #[derive(Debug, PartialEq, Eq)]
        struct FakeBuf {
            id: u32,
            flags: i32,
            size: u32,
            cursor: Option<&'static str>,
        }

        // Case 1: Earlier buffer has cursor A + valid pixels; trailing buffer is cursor-only EMPTY
        // with cursor B -> MUST keep pixel buffer 1 AND emit cursor B (never discard valid pixels!).
        let mut q1 = VecDeque::from([
            FakeBuf {
                id: 1,
                flags: spa::sys::SPA_CHUNK_FLAG_NONE as i32,
                size: 1024,
                cursor: Some("arrow"),
            },
            FakeBuf {
                id: 2,
                flags: spa::sys::SPA_CHUNK_FLAG_EMPTY as i32,
                size: 1024,
                cursor: Some("ibeam"),
            },
        ]);
        let sel1 = select_newest_pixel_and_cursor(
            || q1.pop_front(),
            |b| b.cursor,
            |_| Some(vec![]),
            |b| chunk_has_valid_pixels(b.flags, 0, b.size, 1024, 1024),
        );
        assert_eq!(sel1.newest_pixel_buf.map(|b| b.id), Some(1));
        assert_eq!(sel1.latest_cursor, Some("ibeam"));

        // Case 2: Earlier buffer has cursor update + corrupted pixels; trailing buffer has valid
        // pixels with NO cursor meta -> MUST keep BOTH the earlier cursor update AND trailing pixels!
        let mut q2 = VecDeque::from([
            FakeBuf {
                id: 10,
                flags: spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32,
                size: 1024,
                cursor: Some("pointer"),
            },
            FakeBuf {
                id: 11,
                flags: spa::sys::SPA_CHUNK_FLAG_NONE as i32,
                size: 1024,
                cursor: None,
            },
        ]);
        let sel2 = select_newest_pixel_and_cursor(
            || q2.pop_front(),
            |b| b.cursor,
            |_| Some(vec![]),
            |b| chunk_has_valid_pixels(b.flags, 0, b.size, 1024, 1024),
        );
        assert_eq!(sel2.newest_pixel_buf.map(|b| b.id), Some(11));
        assert_eq!(sel2.latest_cursor, Some("pointer"));

        // Case 3: Only corrupted / empty buffers -> no pixel frame emitted, cursor still extracted.
        let mut q3 = VecDeque::from([
            FakeBuf {
                id: 20,
                flags: spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32,
                size: 1024,
                cursor: Some("wait"),
            },
            FakeBuf {
                id: 21,
                flags: spa::sys::SPA_CHUNK_FLAG_EMPTY as i32,
                size: 0,
                cursor: None,
            },
        ]);
        let sel3 = select_newest_pixel_and_cursor(
            || q3.pop_front(),
            |b| b.cursor,
            |_| Some(vec![]),
            |b| chunk_has_valid_pixels(b.flags, 0, b.size, 1024, 1024),
        );
        assert!(sel3.newest_pixel_buf.is_none());
        assert_eq!(sel3.latest_cursor, Some("wait"));

        // Case 4: Two valid pixel buffers drained in one callback -> damage rects MUST union!
        let r_a = DamageRect {
            x: 10,
            y: 20,
            width: 100,
            height: 50,
        };
        let r_b = DamageRect {
            x: 300,
            y: 400,
            width: 80,
            height: 60,
        };
        let mut q4 = VecDeque::from([
            FakeBuf {
                id: 30,
                flags: spa::sys::SPA_CHUNK_FLAG_NONE as i32,
                size: 1024,
                cursor: None,
            },
            FakeBuf {
                id: 31,
                flags: spa::sys::SPA_CHUNK_FLAG_NONE as i32,
                size: 1024,
                cursor: None,
            },
        ]);
        let sel4 = select_newest_pixel_and_cursor(
            || q4.pop_front(),
            |b| b.cursor,
            |b| {
                if b.id == 30 {
                    Some(vec![r_a])
                } else {
                    Some(vec![r_b, r_a])
                }
            },
            |b| chunk_has_valid_pixels(b.flags, 0, b.size, 1024, 1024),
        );
        assert_eq!(sel4.newest_pixel_buf.map(|b| b.id), Some(31));
        assert_eq!(sel4.merged_damage, Some(vec![r_a, r_b]));

        // Case 5: Overflowing > MAX_DAMAGE_RECTS unique regions MUST fall back to `None`
        // (pure Spatial AQ) instead of keeping a truncated subset that penalizes dropped rects!
        let mut q5 = VecDeque::from([
            FakeBuf {
                id: 40,
                flags: spa::sys::SPA_CHUNK_FLAG_NONE as i32,
                size: 1024,
                cursor: None,
            },
            FakeBuf {
                id: 41,
                flags: spa::sys::SPA_CHUNK_FLAG_NONE as i32,
                size: 1024,
                cursor: None,
            },
        ]);
        let sel5 = select_newest_pixel_and_cursor(
            || q5.pop_front(),
            |b| b.cursor,
            |b| {
                let base = if b.id == 40 { 0u16 } else { 40u16 };
                Some(
                    (0..40u16)
                        .map(|i| DamageRect {
                            x: (base + i) * 10,
                            y: 0,
                            width: 10,
                            height: 10,
                        })
                        .collect(),
                )
            },
            |b| chunk_has_valid_pixels(b.flags, 0, b.size, 1024, 1024),
        );
        assert_eq!(sel5.newest_pixel_buf.map(|b| b.id), Some(41));
        assert_eq!(
            sel5.merged_damage, None,
            "damage union exceeding MAX_DAMAGE_RECTS must fall back to None"
        );
    }

    #[test]
    fn dmabuf_modifier_selection_chunk_validation_and_damage_clamping() {
        let tiled = 0x0300_0000_00e0_8014u64;
        let supported = [tiled, DRM_FORMAT_MOD_LINEAR];
        // Prefer NVIDIA tiled over linear when both are offered.
        assert_eq!(
            select_fixated_modifier(&[DRM_FORMAT_MOD_LINEAR, tiled], &supported),
            Some(tiled)
        );
        // Fall back cleanly to linear when tiled isn't offered.
        assert_eq!(
            select_fixated_modifier(&[DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR], &supported),
            Some(DRM_FORMAT_MOD_LINEAR)
        );
        // Reject when no offered modifier intersects supported EGL modifiers.
        assert_eq!(
            select_fixated_modifier(&[0x0100_0000_0000_0001], &supported),
            None
        );

        let ok = spa::sys::SPA_CHUNK_FLAG_NONE as i32;
        let bad = spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32;
        assert!(dmabuf_chunk_is_valid(ok, 12, 0, 8_294_400, 7680, 1920));
        assert!(dmabuf_chunk_is_valid(
            ok,
            12,
            i32::MAX as u32,
            8_294_400,
            7680,
            1920
        ));
        assert!(!dmabuf_chunk_is_valid(
            ok,
            12,
            (i32::MAX as u32) + 1,
            8_294_400,
            7680,
            1920
        ));
        assert!(!dmabuf_chunk_is_valid(bad, 12, 0, 8_294_400, 7680, 1920));
        assert!(!dmabuf_chunk_is_valid(ok, -1, 0, 8_294_400, 7680, 1920));
        assert!(!dmabuf_chunk_is_valid(ok, 12, 0, 0, 7680, 1920));
        assert!(!dmabuf_chunk_is_valid(ok, 12, 0, 8_294_400, 1024, 1920));

        assert_eq!(
            video_format_to_drm_fourcc(VideoFormat::BGRA),
            Some(DRM_FORMAT_ARGB8888)
        );
        assert_eq!(
            video_format_to_drm_fourcc(VideoFormat::BGRx),
            Some(DRM_FORMAT_XRGB8888)
        );
        assert_eq!(
            video_format_to_drm_fourcc(VideoFormat::RGBA),
            Some(DRM_FORMAT_ABGR8888)
        );
        assert_eq!(
            video_format_to_drm_fourcc(VideoFormat::RGBx),
            Some(DRM_FORMAT_XBGR8888)
        );
        assert_eq!(video_format_to_drm_fourcc(VideoFormat::NV12), None);

        // Damage rect clamping: negative origin, out-of-bounds width/height, zero-area filtering.
        let clamped = clamp_damage_rects(
            &[
                (-10, -20, 50, 60),
                (1900, 1070, 100, 100),
                (2000, 0, 10, 10),
                (10, 10, 0, 50),
            ],
            1920,
            1080,
        );
        assert_eq!(
            clamped,
            vec![
                DamageRect {
                    x: 0,
                    y: 0,
                    width: 40,
                    height: 40
                },
                DamageRect {
                    x: 1900,
                    y: 1070,
                    width: 20,
                    height: 10
                },
            ]
        );

        // Serialized DMA-BUF enum format pod must round-trip its VideoModifier choice list.
        let pod_bytes = build_dmabuf_enum_format_pod(1920, 1080, 60, &[tiled, 0]);
        let pod = Pod::from_bytes(&pod_bytes).expect("valid pod");
        assert_eq!(parse_offered_modifiers(pod), vec![tiled, 0]);
    }

    #[test]
    #[ignore = "live KWin ScreenCast zero-copy DMA-BUF vs MemFd -> NVENC HEVC benchmark & pixel readback"]
    fn live_kwin_dmabuf_vs_memfd_nvenc_hevc_benchmark() {
        use std::time::{Duration, Instant};

        use glyph_media::linux_cuda::{egl_display_refcount, CudaPrimaryCtx};
        use glyph_media::{
            create_media_encoder, frame_to_rgba, CodecId, MediaColorInfo, MediaEncoderConfig,
        };

        fn process_cpu_us() -> u64 {
            // SAFETY: `libc::rusage` is a plain C struct safe to zero-initialize.
            let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
            // SAFETY: `RUSAGE_SELF` writes this process's user+system CPU usage into `ru`.
            if unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut ru) } != 0 {
                return 0;
            }
            let u = (ru.ru_utime.tv_sec as u64) * 1_000_000 + (ru.ru_utime.tv_usec as u64);
            let s = (ru.ru_stime.tv_sec as u64) * 1_000_000 + (ru.ru_stime.tv_usec as u64);
            u + s
        }

        fn open_fd_counts() -> (usize, usize) {
            let mut total = 0usize;
            let mut dmabuf = 0usize;
            if let Ok(rd) = std::fs::read_dir("/proc/self/fd") {
                for entry in rd.flatten() {
                    total += 1;
                    if let Ok(target) = std::fs::read_link(entry.path()) {
                        if target.to_string_lossy().contains("dmabuf") {
                            dmabuf += 1;
                        }
                    }
                }
            }
            (total, dmabuf)
        }

        fn run_mode(
            label: &str,
            disable_dmabuf: bool,
            target_frames: usize,
            check_steady_fds: bool,
        ) {
            if disable_dmabuf {
                // SAFETY: single-threaded ignored benchmark test toggling test-only env flag.
                unsafe { std::env::set_var("G3D_DESK_DISABLE_DMABUF", "1") };
            } else {
                // SAFETY: single-threaded ignored benchmark test restoring default DMA-BUF path.
                unsafe { std::env::remove_var("G3D_DESK_DISABLE_DMABUF") };
            }

            let (fds_before, dmabuf_fds_before) = open_fd_counts();
            let mut portal =
                crate::linux::portal::open_portal_session(false, false, None).expect("open portal");
            let pw_fd = portal.take_pipewire_fd().expect("pw fd");
            let s0 = portal.streams.first().expect("stream 0").clone();

            let mailbox = Arc::new(FrameMailbox::new());
            let handle = spawn_pipewire_multi_capture(
                pw_fd,
                vec![PwStreamTarget {
                    node_id: s0.node_id,
                    initial_size: (s0.width, s0.height),
                    mailbox: Arc::clone(&mailbox),
                }],
                60,
            )
            .expect("spawn pw capture");

            let mut enc = create_media_encoder(CodecId::HevcAnnexB).expect("create HEVC encoder");
            let mut configured: Option<(u16, u16)> = None;
            let mut dmabuf_frames = 0usize;
            let mut cpu_frames = 0usize;
            let mut dmg_frames = 0usize;
            let mut empty_dmg_frames = 0usize;
            let mut encode_us_sum = 0u128;
            let mut encode_count = 0usize;
            let mut first_idr_bytes = 0usize;
            let mut p_bytes_sum = 0usize;
            let mut p_bytes_max = 0usize;
            let mut p_count = 0usize;
            let mut readback_ok = false;
            let mut cached_last_frame: Option<MediaFrameInput> = None;
            let mut cpu_start_us = 0u64;

            let start_wall = Instant::now();
            while encode_count < target_frames && start_wall.elapsed() < Duration::from_secs(6) {
                let Some(frame) = mailbox.wait_frame_timeout(Duration::from_millis(500)) else {
                    break;
                };
                let (w, h) = frame.size();
                if configured != Some((w, h)) {
                    enc.configure(MediaEncoderConfig {
                        codec_id: CodecId::HevcAnnexB,
                        width: w,
                        height: h,
                        color_info: MediaColorInfo::Bt709Limited,
                        target_fps: 60,
                        bitrate_kbps: 16_000,
                        max_gop_frames: 120,
                    })
                    .expect("configure NVENC");
                    configured = Some((w, h));
                }
                match &frame {
                    MediaFrameInput::DmaBuf(db) => {
                        dmabuf_frames += 1;
                        if db.damage_rects.is_empty() {
                            empty_dmg_frames += 1;
                        } else {
                            dmg_frames += 1;
                        }
                        if !readback_ok {
                            let (rw, rh, rgba) =
                                frame_to_rgba(&frame).expect("DmaBuf snapshot readback");
                            assert_eq!((rw, rh), (u32::from(w), u32::from(h)));
                            assert_eq!(rgba.len(), usize::from(w) * usize::from(h) * 4);
                            readback_ok = true;
                        }
                    }
                    MediaFrameInput::BgraCpu { .. } | MediaFrameInput::Nv12Cpu { .. } => {
                        cpu_frames += 1;
                    }
                }
                if encode_count == 3 {
                    cpu_start_us = process_cpu_us();
                }
                let t0 = Instant::now();
                let units = enc.encode(&frame).expect("NVENC encode");
                let dt = t0.elapsed().as_micros();
                assert_eq!(units.len(), 1);
                let u = &units[0];
                assert!(u.payload.starts_with(&[0, 0, 0, 1]));
                if encode_count == 0 {
                    assert!(u.flags.is_idr());
                    first_idr_bytes = u.payload.len();
                } else {
                    if encode_count >= 3 {
                        encode_us_sum += dt;
                    }
                    p_bytes_sum += u.payload.len();
                    p_bytes_max = p_bytes_max.max(u.payload.len());
                    p_count += 1;
                }
                cached_last_frame = Some(frame);
                encode_count += 1;
            }
            let cpu_elapsed_us = process_cpu_us().saturating_sub(cpu_start_us);

            // Stop PipeWire BEFORE re-encoding `cached_last_frame` on forced PLI/IDR — proves
            // `Arc<OwnedFd>` keeps the DMA-BUF alive for `session.rs`'s `last_frame` cache!
            handle.stop();
            if let Some(mut last) = cached_last_frame.take() {
                *last.pts_us_mut() = last.pts_us().saturating_add(1);
                enc.request_idr();
                let pli_units = enc
                    .encode(&last)
                    .expect("PLI re-encode of cached last_frame after capture stop");
                assert_eq!(pli_units.len(), 1);
                assert!(pli_units[0].flags.is_idr());
            }

            drop(enc);
            drop(portal);

            // Verify zero leaked CUDA/EGL leases and zero leaked DMA-BUF FDs on teardown!
            let cuda_refs = CudaPrimaryCtx::global().map(|c| c.refcount()).unwrap_or(0);
            let egl_refs = egl_display_refcount();
            let (fds_after, dmabuf_fds_after) = open_fd_counts();
            assert_eq!(cuda_refs, 0, "CUDA primary ctx refcount must return to 0");
            assert_eq!(egl_refs, 0, "EGL display refcount must return to 0");
            assert_eq!(
                dmabuf_fds_after, 0,
                "{label}: leaked {dmabuf_fds_after} DMA-BUF FDs after teardown (before={dmabuf_fds_before})"
            );

            let measured = encode_count.saturating_sub(3).max(1);
            let avg_enc_ms = (encode_us_sum as f64) / (measured as f64) / 1000.0;
            let avg_cpu_ms = (cpu_elapsed_us as f64) / (measured as f64) / 1000.0;
            let avg_p_bytes = p_bytes_sum.checked_div(p_count).unwrap_or(0);
            eprintln!(
                "LIVE_KWIN[{label}]: frames={encode_count} dmabuf={dmabuf_frames} cpu={cpu_frames} dmg_nonempty={dmg_frames} dmg_empty={empty_dmg_frames} avg_enc_ms={avg_enc_ms:.2} avg_cpu_ms={avg_cpu_ms:.2} idr0={first_idr_bytes}B p_avg={avg_p_bytes}B p_max={p_bytes_max}B fds({fds_before}->{fds_after}) dmabuf_fds={dmabuf_fds_after} cuda_ref={cuda_refs} egl_ref={egl_refs}"
            );
            assert!(
                encode_count >= 5,
                "{label}: captured too few frames ({encode_count})"
            );
            if check_steady_fds {
                assert_eq!(
                    fds_after, fds_before,
                    "{label}: steady-state open FD leak ({fds_before} -> {fds_after})"
                );
            }
            if !disable_dmabuf {
                assert!(dmabuf_frames >= 5, "expected live KWin DMA-BUF frames");
                assert!(readback_ok, "expected DMA-BUF snapshot readback to pass");
            } else {
                assert!(cpu_frames >= 5, "expected MemFd fallback CPU frames");
            }
        }

        // Warm once, then benchmark MemFd vs DMA-BUF and verify exact 0 FD delta on steady repeat!
        run_mode("MEMFD_CPU_COPY", true, 40, false);
        run_mode("DMABUF_ZEROCOPY_1", false, 40, false);
        run_mode("DMABUF_ZEROCOPY_2", false, 40, true);
        // SAFETY: restore env before exit.
        unsafe { std::env::remove_var("G3D_DESK_DISABLE_DMABUF") };
    }

    #[test]
    fn monotonic_clock_us_is_positive_and_non_decreasing() {
        let t0 = monotonic_clock_us();
        assert!(t0 > 0, "CLOCK_MONOTONIC must be positive on Linux");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let t1 = monotonic_clock_us();
        assert!(
            t1 >= t0.saturating_add(1_000),
            "expected monotonic advance >= 1000 us: t0={t0}, t1={t1}"
        );
    }

    #[test]
    fn format_negotiation_state_avoids_fixation_loop_and_readvertises_after_ready() {
        let mut st = FormatNegotiationState::Negotiating;
        // Initial fixation sends update_params -> PipeWire clears old format (None): MUST NOT loop.
        st.on_fixate_sent();
        assert!(!st.on_format_cleared(true, false, true, false));
        assert_eq!(st, FormatNegotiationState::Fixating);

        // Fixated format commits.
        st.on_format_ready();
        assert_eq!(st, FormatNegotiationState::Ready);

        // Mid-stream format teardown while active with fixated DMA-BUF -> re-advertise full list.
        assert!(st.on_format_cleared(true, true, true, false));
        assert_eq!(st, FormatNegotiationState::Negotiating);

        // Duplicate clear while already Negotiating must not re-advertise again.
        assert!(!st.on_format_cleared(true, false, true, false));

        // Explicit virtual resize already pushed fresh unfixated params: clear must NOT clobber it.
        st.on_format_ready();
        assert!(!st.on_format_cleared(true, true, true, true));
        assert_eq!(st, FormatNegotiationState::Negotiating);

        // Stream disconnecting/inactive or MemFd-only must NOT re-advertise DMA-BUF list.
        st.on_format_ready();
        assert!(!st.on_format_cleared(false, true, true, false));
        st.on_format_ready();
        assert!(!st.on_format_cleared(true, false, true, false));
        st.on_format_ready();
        assert!(!st.on_format_cleared(true, true, false, false));
    }

    #[test]
    fn dmabuf_backing_size_guard_rejects_shrunk_zero_and_overflow_buffers() {
        // Exact full-size 3808x2328 RGBA/BGRA buffer (35,460,096 bytes) and tiled-padded buffer.
        let full_stride = 3808 * 4;
        let full_bytes = u64::from(full_stride) * 2328;
        assert!(dmabuf_backing_size_is_valid(
            full_bytes,
            0,
            full_stride,
            3808,
            2328
        ));
        let padded_stride = full_stride + 256;
        let padded_bytes = u64::from(padded_stride) * 2328 + 4096 * 64;
        assert!(dmabuf_backing_size_is_valid(
            padded_bytes,
            0,
            padded_stride,
            3808,
            2328
        ));
        // Tight backing that was enough for unpadded stride must fail once stride is wider.
        assert!(!dmabuf_backing_size_is_valid(
            full_bytes + 4096 * 64,
            0,
            padded_stride,
            3808,
            2328
        ));
        // Synthetic/driver FD reporting 0 bytes passes through when geometry itself is valid.
        assert!(dmabuf_backing_size_is_valid(0, 0, full_stride, 3808, 2328));

        // Exact reproduction of cross-worker shrink bug: 1904x1164 backing vs 3808x2328 format!
        let shrunk_bytes = 1904u64 * 4 * 1164;
        assert!(!dmabuf_backing_size_is_valid(
            shrunk_bytes,
            0,
            full_stride,
            3808,
            2328
        ));
        // Non-zero offset pushing required bytes past backing size must fail.
        assert!(!dmabuf_backing_size_is_valid(
            full_bytes,
            64,
            full_stride,
            3808,
            2328
        ));
        // Zero dimensions, zero stride, or stride < width * 4 (including extreme width where
        // 4 * width exceeds u32::MAX) must fail even with backing_bytes == 0.
        assert!(!dmabuf_backing_size_is_valid(0, 0, full_stride, 0, 2328));
        assert!(!dmabuf_backing_size_is_valid(0, 0, full_stride, 3808, 0));
        assert!(!dmabuf_backing_size_is_valid(0, 0, 0, 3808, 2328));
        assert!(!dmabuf_backing_size_is_valid(
            full_bytes, 0, 1024, 3808, 2328
        ));
        assert!(!dmabuf_backing_size_is_valid(
            u64::MAX,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            u32::MAX
        ));
        // Maximum valid u32 geometry (width = u32::MAX / 4, stride = u32::MAX) fits cleanly in u64.
        assert!(dmabuf_backing_size_is_valid(
            u64::MAX,
            u32::MAX,
            u32::MAX,
            u32::MAX / 4,
            u32::MAX
        ));
        assert!(!dmabuf_backing_size_is_valid(
            1,
            u32::MAX,
            u32::MAX,
            u32::MAX / 4,
            u32::MAX
        ));
    }

    #[test]
    fn unexpected_unconnected_transition_closes_mailbox_unless_local_or_already_closed() {
        use pw::stream::StreamState as S;

        for old in [S::Connecting, S::Paused, S::Streaming] {
            assert!(
                should_close_on_unexpected_unconnected(&old, &S::Unconnected, false, false),
                "expected {old:?} -> Unconnected to close mailbox"
            );
            assert!(
                !should_close_on_unexpected_unconnected(&old, &S::Unconnected, true, false),
                "local disconnect must not trigger unexpected disconnect error"
            );
            assert!(
                !should_close_on_unexpected_unconnected(&old, &S::Unconnected, false, true),
                "already-closed mailbox must be a no-op"
            );
        }
        assert!(!should_close_on_unexpected_unconnected(
            &S::Unconnected,
            &S::Unconnected,
            false,
            false
        ));
        assert!(!should_close_on_unexpected_unconnected(
            &S::Error("boom".to_owned()),
            &S::Unconnected,
            false,
            false
        ));
        assert!(!should_close_on_unexpected_unconnected(
            &S::Streaming,
            &S::Paused,
            false,
            false
        ));
    }

    #[test]
    fn screencast_stream_props_disable_wireplumber_auto_reconnect() {
        let props = build_screencast_stream_props();
        assert_eq!(props.get(*pw::keys::MEDIA_TYPE), Some("Video"));
        assert_eq!(props.get(*pw::keys::MEDIA_CATEGORY), Some("Capture"));
        assert_eq!(props.get(*pw::keys::MEDIA_ROLE), Some("ScreenCast"));
        assert_eq!(props.get(*pw::keys::NODE_DONT_RECONNECT), Some("true"));
    }
}
