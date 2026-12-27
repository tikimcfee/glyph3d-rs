//! Multi-stream PipeWire 0.10 video capture over ONE XDG Portal `OpenPipeWireRemote` FD.
//!
//! Connects `1..N` `StreamRc` instances (one per shared monitor) to the same `CoreRc` inside ONE
//! `MainLoopRc` thread:
//! - Drains queued buffers inside `.process()` and forwards strictly the newest frame into each
//!   monitor's [`FrameMailbox`] (1-frame capture latency, zero backlog).
//! - Supports per-stream disconnect (`disconnect_stream(idx)`) and virtual-monitor resize
//!   (`request_resize(idx, w, h)`).

use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::thread;

use glyph_media::{base64_encode, bgra_to_rgba, MediaColorInfo, MediaFrameInput, PairedControlMsg};
use pipewire as pw;
use pw::{properties::properties, spa};
use spa::buffer::meta::MetaCursor;
use spa::param::video::VideoFormat;
use spa::pod::Pod;

use crate::session::FrameMailbox;

/// Kernel `CLOCK_MONOTONIC` timestamp in microseconds so separate `g3d-desk` worker processes
/// (video `screen` and audio `rt`) share one cross-stream OS monotonic clock.
#[must_use]
fn monotonic_clock_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `CLOCK_MONOTONIC` is always valid on Linux and `ts` is writable stack storage.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add((ts.tv_nsec as u64) / 1_000)
}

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

/// Result of draining all queued buffers from one PipeWire `.process()` callback.
struct DrainSelection<B, C> {
    newest_pixel_buf: Option<B>,
    latest_cursor: Option<C>,
}

/// Inspect EVERY queued buffer in arrival order:
/// - Extract cursor metadata from every buffer so a trailing pixel buffer never drops an earlier
///   cursor-shape update.
/// - Keep strictly the newest buffer carrying valid, non-empty, non-corrupted pixel data so a
///   trailing cursor-only (`SPA_CHUNK_FLAG_EMPTY`) or corrupted (`SPA_CHUNK_FLAG_CORRUPTED`)
///   buffer never discards an earlier valid hover pixel frame.
fn select_newest_pixel_and_cursor<B, C>(
    mut next_buf: impl FnMut() -> Option<B>,
    mut extract_cursor: impl FnMut(&B) -> Option<C>,
    mut has_valid_pixels: impl FnMut(&mut B) -> bool,
) -> DrainSelection<B, C> {
    let mut newest_pixel_buf = None;
    let mut latest_cursor = None;
    while let Some(mut buf) = next_buf() {
        if let Some(cursor) = extract_cursor(&buf) {
            latest_cursor = Some(cursor);
        }
        if has_valid_pixels(&mut buf) {
            newest_pixel_buf = Some(buf);
        }
    }
    DrainSelection {
        newest_pixel_buf,
        latest_cursor,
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

struct StreamState {
    idx: usize,
    format: spa::param::video::VideoInfoRaw,
    has_format: bool,
    last_cursor_hash: Option<u64>,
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
    let mut listeners = Vec::with_capacity(targets.len());

    for (idx, target) in targets.into_iter().enumerate() {
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            &format!("g3d-desk-mon-{idx}"),
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "ScreenCast",
            },
        )
        .map_err(|e| format!("StreamRc::new({idx}): {e}"))?;

        let state = StreamState {
            idx,
            format: spa::param::video::VideoInfoRaw::default(),
            has_format: false,
            last_cursor_hash: None,
            mailbox: target.mailbox,
        };

        let listener = stream
            .add_local_listener_with_user_data(state)
            .state_changed(move |_, st, old, new| {
                log::info!("g3d-desk PipeWire mon[{}]: {old:?} -> {new:?}", st.idx);
                if matches!(new, pw::stream::StreamState::Error(_)) {
                    st.mailbox.close();
                }
            })
            .param_changed(|stream, st, id, param| {
                let Some(param) = param else { return };
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param)
                else {
                    return;
                };
                if media_type != spa::param::format::MediaType::Video
                    || media_subtype != spa::param::format::MediaSubtype::Raw
                {
                    return;
                }
                if st.format.parse(param).is_ok() {
                    st.has_format = true;
                    log::info!(
                        "g3d-desk PipeWire mon[{}] format: {:?} {}x{} @ {}/{}",
                        st.idx,
                        st.format.format(),
                        st.format.size().width,
                        st.format.size().height,
                        st.format.framerate().num,
                        st.format.framerate().denom,
                    );
                    let meta_bytes = build_cursor_meta_pod();
                    if let Some(meta_pod) = Pod::from_bytes(&meta_bytes) {
                        let mut p = [meta_pod];
                        if let Err(err) = stream.update_params(&mut p) {
                            log::debug!(
                                "g3d-desk PipeWire mon[{}] cursor meta negotiation: {err}",
                                st.idx
                            );
                        }
                    }
                }
            })
            .process(|stream, st| {
                let can_emit = st.has_format && !st.mailbox.is_closed();
                let w = st.format.size().width;
                let h = st.format.size().height;
                let fmt = st.format.format();
                // Inspect EVERY queued buffer in arrival order: capture cursor-shape metadata
                // from every buffer and retain strictly the newest valid, non-empty,
                // non-corrupted pixel buffer (so trailing cursor-only EMPTY buffers never discard
                // an earlier valid pixel frame or flash stale MemFd contents).
                let selection = select_newest_pixel_and_cursor(
                    || stream.dequeue_buffer(),
                    |buf| {
                        if !can_emit {
                            return None;
                        }
                        extract_cursor_shape(buf, &mut st.last_cursor_hash)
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

        let initial_pod =
            build_format_pod(target.initial_size.0, target.initial_size.1, target_fps);
        let mut params = [Pod::from_bytes(&initial_pod)
            .ok_or_else(|| "invalid PipeWire format pod".to_owned())?];
        stream
            .connect(
                spa::utils::Direction::Input,
                Some(target.node_id),
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(|e| format!("PipeWire stream.connect(node={}): {e}", target.node_id))?;

        streams.push(stream);
        listeners.push(listener);
    }

    let ml_cmd = mainloop.clone();
    let streams_cmd = streams.clone();
    let _cmd_attach = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCmd::Stop => {
            ml_cmd.quit();
        }
        PwCmd::Disconnect { idx } => {
            if let Some(stream) = streams_cmd.get(idx) {
                let _ = stream.disconnect();
            }
        }
        PwCmd::Resize { idx, width, height } => {
            if let Some(stream) = streams_cmd.get(idx) {
                let pod_bytes = build_format_pod(u32::from(width), u32::from(height), target_fps);
                if let Some(pod) = Pod::from_bytes(&pod_bytes) {
                    let mut p = [pod];
                    if let Err(err) = stream.update_params(&mut p) {
                        log::warn!(
                            "g3d-desk PipeWire mon[{idx}] resize to {width}x{height} failed: {err}"
                        );
                    }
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

fn extract_cursor_shape(
    buffer: &pw::buffer::Buffer<'_>,
    last_hash: &mut Option<u64>,
) -> Option<PairedControlMsg> {
    let cursor = buffer.find_meta::<MetaCursor>()?;
    if !cursor.is_valid() {
        return None;
    }
    let bm = cursor.bitmap()?;
    if !bm.is_valid() {
        return None;
    }
    let src_w = bm.size().width as usize;
    let src_h = bm.size().height as usize;
    if src_w == 0 || src_h == 0 {
        if *last_hash == Some(0) {
            return None;
        }
        *last_hash = Some(0);
        return Some(PairedControlMsg::CursorShape {
            hash: 0,
            width: 0,
            height: 0,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_b64: String::new(),
        });
    }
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
    if *last_hash == Some(hash) {
        return None;
    }
    *last_hash = Some(hash);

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
            |b| chunk_has_valid_pixels(b.flags, 0, b.size, 1024, 1024),
        );
        assert!(sel3.newest_pixel_buf.is_none());
        assert_eq!(sel3.latest_cursor, Some("wait"));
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
}
