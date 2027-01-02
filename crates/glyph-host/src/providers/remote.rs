//! [`RemoteStreamProvider`]: a remote dirty-tile pixel stream backed by
//! [`glyph_port::remote::RemoteStreamClient`]. (Terminals on other hosts are ordinary terminal
//! windows whose namespace is reached through the bus's `stream.sock`.)
//!
//! Framing, `Raw`/`Rle4`/`Deflate`/`SOLID_FILL` decoding, and mailbox bounding run on
//! `RemoteStreamClient`'s background threads so the compositor UI thread never decodes frames or
//! blocks on peer I/O. `StageApp::drain_remote_stream_events()` drains batches **before**
//! `upload_provider_pixels()` (fixing the final-frame idle strand), uploads `Vec<PixelBatch>`
//! atomically in FIFO order, and emits cumulative `BatchAck` immediately after upload.

use std::collections::VecDeque;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use glyph_compose::SurfaceOverlay;
use glyph_port::remote::{validate_remote_addr, RemoteStreamClient, RemoteStreamEvent};
use glyph_port::{
    truncate_utf8_bytes, ColorSpace, CompositorMessage, ContentKind, ExternalTextureDesc,
    Modifiers, PaneCursor, PixelBatch, PixelFormat, RemotePacket, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider, DEFAULT_INFLIGHT_WINDOW_DESKTOP, DEFAULT_SCALE_FP8,
    MAX_INLINE_CLIPBOARD_BYTES, MAX_RING_DIM, MAX_SCALE_FP8, MIN_SCALE_FP8,
};
use glyph_wm::{Rect2D, SurfaceId};

use super::overlays::{OverlayBatchState, OverlaySet};
use super::pixels::{validate_batch, AckMode, PixelSurface, SurfaceLifecycle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveSurfaceState {
    surface_gen: u32,
    width: u32,
    height: u32,
    scale_fp8: u16,
    format: PixelFormat,
    color_space: ColorSpace,
    premultiplied: bool,
}

impl ActiveSurfaceState {
    fn from_batch(batch: &PixelBatch) -> Self {
        Self {
            surface_gen: batch.surface_gen,
            width: batch.width,
            height: batch.height,
            scale_fp8: batch.scale_fp8,
            format: batch.format,
            color_space: batch.color_space,
            premultiplied: batch.premultiplied,
        }
    }
}

/// Convert a display DPI scale factor to 8.8 fixed point (`1.0 -> 256`, `2.0 -> 512`).
#[must_use]
pub fn scale_factor_to_fp8(scale_factor: f32) -> u16 {
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return DEFAULT_SCALE_FP8;
    }
    (f64::from(scale_factor.clamp(0.25, 16.0)) * 256.0)
        .round()
        .clamp(64.0, f64::from(u16::MAX)) as u16
}

/// 2-impl transport seam for [`RemoteStreamProvider`]:
/// - Production: [`RemoteStreamClient`] (threaded Unix/TCP stream).
/// - Verification tests: `SimRemoteLink` backed by [`glyph_port::remote::RemoteStreamEndpoint`]
///   over `glyph_sim::SimNet`.
pub(crate) trait RemoteStreamLink: Send {
    fn send(&self, packet: RemotePacket) -> bool;
    fn drain_events(&self) -> Vec<RemoteStreamEvent>;
}

impl RemoteStreamLink for RemoteStreamClient {
    fn send(&self, packet: RemotePacket) -> bool {
        RemoteStreamClient::send(self, packet)
    }

    fn drain_events(&self) -> Vec<RemoteStreamEvent> {
        RemoteStreamClient::drain_events(self)
    }
}

/// A remote dirty-tile pixel stream presented as an [`ContentKind::ExternalTexture`] surface.
///
/// Wraps [`glyph_port::remote::RemoteStreamClient`]: all transport I/O, framing, and tile
/// decoding run off the UI thread.
pub struct RemoteStreamProvider {
    surface_id: SurfaceId,
    addr: String,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    client: Box<dyn RemoteStreamLink>,
    pending_batches: VecDeque<PixelBatch>,
    active_state: Option<ActiveSurfaceState>,
    shown_scale_fp8: u16,
    output_scale_fp8: u16,
    last_configure_serial: u64,
    last_visible_sent: Option<bool>,
    /// Latest Stage keyboard focus for this pane, forwarded as [`RemotePacket::Focus`] on change
    /// and replayed on (re)connect.
    last_focus_sent: Option<bool>,
    last_pace_hz_sent: Option<u16>,
    peer_inflight_window: u16,
    peer_max_dim: u32,
    awaiting_full: bool,
    dropped_max_ack: Option<u64>,
    connected: bool,
    /// Keys currently depressed on this remote stream (`(id, logical_key, physical_code)`),
    /// released synthetically on focus loss, hide, or close so remote peers never latch keys.
    held_keys: Vec<(String, String, Option<String>)>,
    cursor: Option<PaneCursor>,
    cursor_dirty: bool,
    pending_clipboard: Option<(String, bool)>,
    last_host_clipboard_sent: Option<String>,
    overlays: OverlaySet,
    overlay_visual_dirty: bool,
    lifecycle: SurfaceLifecycle,
}

impl RemoteStreamProvider {
    fn from_client(
        surface_id: SurfaceId,
        texture_id: u64,
        addr: String,
        title: Option<String>,
        client: RemoteStreamClient,
    ) -> Self {
        Self::from_link(surface_id, texture_id, addr, title, Box::new(client))
    }

    fn from_link(
        surface_id: SurfaceId,
        texture_id: u64,
        addr: String,
        title: Option<String>,
        client: Box<dyn RemoteStreamLink>,
    ) -> Self {
        let title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("remote {addr}"));
        Self {
            surface_id,
            addr,
            meta: SurfaceMeta {
                title,
                app_id: "glyph.remote-stream".to_owned(),
                kind: ContentKind::ExternalTexture,
                ..SurfaceMeta::default()
            },
            pixels: PixelSurface::new(texture_id, AckMode::Explicit),
            client,
            pending_batches: VecDeque::new(),
            active_state: None,
            shown_scale_fp8: DEFAULT_SCALE_FP8,
            output_scale_fp8: DEFAULT_SCALE_FP8,
            last_configure_serial: 0,
            last_visible_sent: None,
            last_focus_sent: None,
            last_pace_hz_sent: None,
            peer_inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
            peer_max_dim: MAX_RING_DIM,
            awaiting_full: false,
            dropped_max_ack: None,
            connected: false,
            held_keys: Vec::new(),
            cursor: None,
            cursor_dirty: false,
            pending_clipboard: None,
            last_host_clipboard_sent: None,
            overlays: OverlaySet::new(),
            overlay_visual_dirty: false,
            lifecycle: SurfaceLifecycle::new(),
        }
    }

    /// Start connecting to `addr` in the background; the window opens at once and closes
    /// itself (`Unregister`) if the connection fails or ends.
    pub fn connect(
        surface_id: SurfaceId,
        texture_id: u64,
        addr: &str,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        validate_remote_addr(addr)?;
        let client = RemoteStreamClient::connect_background(addr, wake)?;
        Ok(Self::from_client(
            surface_id,
            texture_id,
            addr.trim().to_owned(),
            title,
            client,
        ))
    }

    /// Attach to an already-connected `UnixStream` (such as an in-place upgraded `data.sock`
    /// stream from `agent-busd`).
    #[cfg(test)]
    pub fn from_unix_stream(
        surface_id: SurfaceId,
        texture_id: u64,
        stream: UnixStream,
        label: String,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let client = RemoteStreamClient::from_unix_stream(stream, label.clone(), wake)?;
        Ok(Self::from_client(
            surface_id, texture_id, label, title, client,
        ))
    }

    /// Dial a Unix stream (e.g. `<bus_dir>/data.sock`) on a background thread so Stage's UI
    /// thread never blocks on bus/peer handshakes; the window opens immediately and unregisters
    /// itself if the dial fails or ends.
    pub fn connect_via_opener<F>(
        surface_id: SurfaceId,
        texture_id: u64,
        label: String,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<UnixStream, String> + Send + 'static,
    {
        let client = RemoteStreamClient::from_unix_opener_background(label.clone(), wake, opener)?;
        Ok(Self::from_client(
            surface_id, texture_id, label, title, client,
        ))
    }

    pub fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    #[must_use]
    pub fn pane_cursor(&self) -> Option<&PaneCursor> {
        self.cursor.as_ref()
    }

    pub fn take_cursor_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.cursor_dirty, false)
    }

    pub fn take_pending_clipboard(&mut self) -> Option<(String, bool)> {
        self.pending_clipboard.take()
    }

    pub fn take_overlay_visual_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.overlay_visual_dirty, false)
    }

    /// Push host clipboard text to the remote guest (deduplicated against the last value sent or
    /// received from this peer so focus gain never echoes back).
    pub fn sync_host_clipboard(&mut self, text: &str) {
        let clamped = truncate_utf8_bytes(text, MAX_INLINE_CLIPBOARD_BYTES);
        if clamped.is_empty() || self.lifecycle.is_closed() {
            return;
        }
        if self.last_host_clipboard_sent.as_deref() == Some(clamped) {
            return;
        }
        self.last_host_clipboard_sent = Some(clamped.to_owned());
        if self.connected {
            self.send(RemotePacket::SetClipboard {
                text: clamped.to_owned(),
                primary: false,
            });
        }
    }

    #[must_use]
    pub fn overlays(&self) -> Vec<SurfaceOverlay> {
        self.overlays.overlays()
    }

    #[must_use]
    pub fn popup_overlay_rects(&self) -> Vec<Rect2D> {
        self.overlays.popup_overlay_rects()
    }

    pub fn dismiss_grab_popups(&mut self) -> bool {
        if !self.connected || self.lifecycle.is_closed() || !self.overlays.has_grab() {
            return false;
        }
        self.send(RemotePacket::DismissOverlays);
        true
    }

    pub fn stale_overlay_texture_ids(&mut self) -> Vec<u64> {
        self.overlays.take_stale_texture_ids()
    }

    pub fn drain_all_overlay_texture_ids(&mut self) -> Vec<u64> {
        self.overlays.drain_all_texture_ids()
    }

    /// Attach a deterministic test transport implementing [`RemoteStreamLink`].
    #[cfg(test)]
    pub(crate) fn from_link_for_test(
        surface_id: SurfaceId,
        texture_id: u64,
        label: String,
        title: Option<String>,
        link: Box<dyn RemoteStreamLink>,
    ) -> Self {
        Self::from_link(surface_id, texture_id, label, title, link)
    }

    /// Currently depressed keys tracked by this provider (`(id, logical_key, physical_code)`).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn held_keys(&self) -> &[(String, String, Option<String>)] {
        &self.held_keys
    }

    /// Whether this provider's lifecycle has transitioned to closed.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_closed(&self) -> bool {
        self.lifecycle.is_closed()
    }

    /// Raw `connected` flag (independent of `lifecycle.is_closed()`) for verifying that late
    /// `Connected` events never mutate closed providers.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_raw_connected(&self) -> bool {
        self.connected
    }

    /// Number of decoded batches queued and waiting for GPU upload.
    #[cfg(test)]
    #[must_use]
    pub fn pending_batch_count(&self) -> usize {
        self.pending_batches.len()
    }

    /// Update the hosting output's DPI scale factor, re-sending `Configure` when connected and
    /// sized so HiDPI producers (e.g. `2x` Retina) render at native backing scale.
    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        let next = scale_factor_to_fp8(scale_factor);
        if next == self.output_scale_fp8 {
            return;
        }
        self.output_scale_fp8 = next;
        if self.connected && !self.lifecycle.is_closed() {
            let (width, height) = self.pixels.expect_px();
            if width > 0 && height > 0 {
                self.send(RemotePacket::Configure {
                    serial: self.last_configure_serial,
                    width,
                    height,
                    scale_fp8: self.output_scale_fp8,
                });
            }
        }
    }

    fn send(&self, packet: RemotePacket) -> bool {
        !self.lifecycle.is_closed() && self.client.send(packet)
    }

    /// Release all currently depressed keys synthetically so focus loss, hiding, or closing never
    /// leaves latched keys on the remote peer.
    fn release_held_keys(&mut self) {
        if self.held_keys.is_empty() {
            return;
        }
        let held = std::mem::take(&mut self.held_keys);
        if !self.connected || self.lifecycle.is_closed() {
            return;
        }
        for (_, key, code) in held {
            self.send(RemotePacket::Input {
                event: SurfaceInput::Key {
                    key,
                    code,
                    text: None,
                    pressed: false,
                    repeat: false,
                    mods: Modifiers::default(),
                },
            });
        }
    }

    fn record_dropped_ack(&mut self, ack: Option<u64>) {
        if let Some(a) = ack {
            self.dropped_max_ack = Some(self.dropped_max_ack.map_or(a, |cur| cur.max(a)));
        }
    }

    fn request_full_once(&mut self, reason: String) {
        if self.awaiting_full {
            return;
        }
        self.awaiting_full = true;
        while let Some(old) = self.pending_batches.pop_front() {
            self.record_dropped_ack(old.ack_configure);
        }
        self.send(RemotePacket::RequestFull { reason });
    }

    /// Drain decoded events from [`RemoteStreamClient`] into this provider's pending FIFO batch
    /// queue. Called by `StageApp::drain_remote_stream_events()` **before**
    /// `upload_provider_pixels()` so the final batch before `0 bps` idle uploads and renders on
    /// the very same tick without stranding.
    pub fn drain_client_events(&mut self) -> bool {
        let events = self.client.drain_events();
        if events.is_empty() || self.lifecycle.is_closed() {
            return false;
        }
        let mut dropped_ack_seq: Option<u32> = None;
        let fold_seq = |dst: &mut Option<u32>, seq: u32| {
            *dst = Some(match *dst {
                Some(prev) if seq.wrapping_sub(prev) >= 0x8000_0000 => prev,
                _ => seq,
            });
        };
        for ev in events {
            match ev {
                RemoteStreamEvent::Connected => {
                    self.connected = true;
                    let (w, h) = self.pixels.expect_px();
                    if w > 0 && h > 0 {
                        self.send(RemotePacket::Configure {
                            serial: self.last_configure_serial,
                            width: w,
                            height: h,
                            scale_fp8: self.output_scale_fp8,
                        });
                    }
                    if let Some(visible) = self.last_visible_sent {
                        self.send(RemotePacket::Visibility { visible });
                    }
                    if let Some(focused) = self.last_focus_sent {
                        self.send(RemotePacket::Focus { focused });
                        if focused {
                            if let Some(text) = self.last_host_clipboard_sent.clone() {
                                self.send(RemotePacket::SetClipboard {
                                    text,
                                    primary: false,
                                });
                            }
                        }
                    }
                    if let Some(hz) = self.last_pace_hz_sent {
                        self.send(RemotePacket::SetPace { hz });
                    }
                }
                RemoteStreamEvent::Hello {
                    meta,
                    inflight_window,
                    max_dim,
                    ..
                } => {
                    if inflight_window > 0 {
                        self.peer_inflight_window = inflight_window;
                    }
                    if max_dim > 0 {
                        self.peer_max_dim = max_dim.min(MAX_RING_DIM);
                    }
                    if !meta.title.trim().is_empty() && meta.title != self.meta.title {
                        self.meta.title = meta.title;
                        self.lifecycle.mark_title_dirty();
                    }
                }
                RemoteStreamEvent::Batch(mut batch) => match validate_batch(&batch) {
                    Ok(()) => {
                        let layer = batch.layer;
                        if layer == 0 {
                            if batch.full_frame {
                                let mut max_ack = batch.ack_configure;
                                if let Some(a) = self.dropped_max_ack.take() {
                                    max_ack = Some(max_ack.map_or(a, |cur| cur.max(a)));
                                }
                                let mut kept = VecDeque::with_capacity(self.pending_batches.len());
                                for old in self.pending_batches.drain(..) {
                                    if old.layer == 0 {
                                        if let Some(a) = old.ack_configure {
                                            max_ack = Some(max_ack.map_or(a, |cur| cur.max(a)));
                                        }
                                    } else {
                                        kept.push_back(old);
                                    }
                                }
                                self.pending_batches = kept;
                                batch.ack_configure = max_ack;
                                self.awaiting_full = false;
                                self.pending_batches.push_back(batch);
                            } else if !self.awaiting_full {
                                self.pending_batches.push_back(batch);
                            } else {
                                self.record_dropped_ack(batch.ack_configure);
                            }
                        } else if self.overlays.contains(layer) {
                            if batch.full_frame {
                                self.pending_batches.retain(|old| old.layer != layer);
                                self.overlays.set_awaiting_full(layer, false);
                                self.pending_batches.push_back(batch);
                            } else if !self.overlays.is_awaiting_full(layer) {
                                self.pending_batches.push_back(batch);
                            } else {
                                fold_seq(&mut dropped_ack_seq, batch.batch_seq);
                            }
                        } else {
                            // Unregistered or capped overlay layer: advance BatchAck so a
                            // `inflight_window = 1` guest stream never freezes.
                            fold_seq(&mut dropped_ack_seq, batch.batch_seq);
                        }
                    }
                    Err(err) => {
                        if batch.layer == 0 {
                            self.record_dropped_ack(batch.ack_configure);
                        }
                        log::warn!("glyph-host: remote stream {} bad batch: {err}", self.addr);
                        self.request_full_once(format!("invalid_batch: {err}"));
                    }
                },
                RemoteStreamEvent::CursorChanged(cursor) => {
                    if self.cursor.as_ref() != Some(&cursor) {
                        self.cursor = Some(cursor);
                        self.cursor_dirty = true;
                    }
                }
                RemoteStreamEvent::ClipboardSet { text, primary } => {
                    if !primary {
                        self.last_host_clipboard_sent = Some(text.clone());
                    }
                    self.pending_clipboard = Some((text, primary));
                }
                RemoteStreamEvent::OverlayUpserted(overlay) => {
                    if self.overlays.upsert(overlay) {
                        self.overlay_visual_dirty = true;
                    }
                }
                RemoteStreamEvent::OverlayRemoved { id } => {
                    let (existed, _, _) = self.overlays.remove(id);
                    for b in &self.pending_batches {
                        if b.layer == id {
                            fold_seq(&mut dropped_ack_seq, b.batch_seq);
                        }
                    }
                    self.pending_batches.retain(|b| b.layer != id);
                    if existed {
                        self.overlay_visual_dirty = true;
                    }
                }
                RemoteStreamEvent::Pong { .. } => {}
                RemoteStreamEvent::Closed { reason } => {
                    if let Some(reason) = reason {
                        log::info!("glyph-host: remote stream {} closed: {reason}", self.addr);
                    }
                    self.connected = false;
                    self.held_keys.clear();
                    let _ = self.overlays.close_all();
                    self.lifecycle.mark_closed();
                }
            }
        }
        if let Some(last_batch_seq) = dropped_ack_seq {
            if self.connected && !self.lifecycle.is_closed() {
                self.send(RemotePacket::BatchAck {
                    last_batch_seq,
                    window: None,
                });
            }
        }
        true
    }

    /// Upload all pending [`PixelBatch`]es in strict FIFO order (both `layer == 0` main pane and
    /// `layer != 0` overlay layers), enforcing per-layer `surface_gen` / geometry / format guards
    /// before touching GPU textures and emitting one cumulative `BatchAck` right after upload.
    ///
    /// Returns `(any_main_uploaded, any_overlay_uploaded)`.
    pub fn upload_batches_with_alloc(
        &mut self,
        alloc_tex_id: &mut dyn FnMut() -> u64,
        upload: &mut dyn FnMut(u64, &PixelBatch) -> bool,
    ) -> (bool, bool) {
        let batches = self.take_pixel_batches();
        if batches.is_empty() {
            return (false, false);
        }
        let main_tex_id = self.pixels.texture_id();
        let mut main_uploaded = false;
        let mut overlay_uploaded = false;
        let mut acked_any = false;
        let mut last_uploaded_seq: u32 = 0;
        let mut mismatch_reason: Option<String> = None;

        for batch in batches {
            if batch.layer == 0 {
                let expected = ActiveSurfaceState::from_batch(&batch);
                if !batch.full_frame {
                    match self.active_state {
                        None => {
                            mismatch_reason = Some("patch_without_full_frame".to_owned());
                            break;
                        }
                        Some(cur) if cur.surface_gen != expected.surface_gen => {
                            mismatch_reason = Some(format!(
                                "surface_gen_mismatch: got {} expected {}",
                                expected.surface_gen, cur.surface_gen
                            ));
                            break;
                        }
                        Some(cur) if cur != expected => {
                            mismatch_reason =
                                Some("surface_geometry_or_format_mismatch".to_owned());
                            break;
                        }
                        Some(_) => {}
                    }
                }
                if upload(main_tex_id, &batch) {
                    self.active_state = Some(expected);
                    self.shown_scale_fp8 = batch.scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8);
                    self.pixels.mark_batch_presented(&batch);
                    self.awaiting_full = false;
                    main_uploaded = true;
                    acked_any = true;
                    last_uploaded_seq = batch.batch_seq;
                } else {
                    self.record_dropped_ack(batch.ack_configure);
                    mismatch_reason = Some("compositor_upload_rejected".to_owned());
                    break;
                }
            } else {
                let Some(ov_tex_id) = self.overlays.texture_id_or_alloc(batch.layer, alloc_tex_id)
                else {
                    // Overlay was removed before its batch uploaded: advance ack cleanly.
                    acked_any = true;
                    last_uploaded_seq = batch.batch_seq;
                    continue;
                };
                let expected = OverlayBatchState::from_batch(&batch);
                if !batch.full_frame {
                    match self.overlays.batch_state(batch.layer) {
                        None => {
                            self.overlays.set_awaiting_full(batch.layer, true);
                            mismatch_reason =
                                Some(format!("overlay_{}_patch_without_full_frame", batch.layer));
                            break;
                        }
                        Some(cur) if cur != expected => {
                            self.overlays.set_awaiting_full(batch.layer, true);
                            mismatch_reason =
                                Some(format!("overlay_{}_surface_state_mismatch", batch.layer));
                            break;
                        }
                        Some(_) => {}
                    }
                }
                if upload(ov_tex_id, &batch) {
                    self.overlays.mark_batch_presented(batch.layer, expected);
                    overlay_uploaded = true;
                    acked_any = true;
                    last_uploaded_seq = batch.batch_seq;
                } else {
                    self.overlays.set_awaiting_full(batch.layer, true);
                    mismatch_reason = Some("overlay_compositor_upload_rejected".to_owned());
                    break;
                }
            }
        }

        if acked_any {
            self.send(RemotePacket::BatchAck {
                last_batch_seq: last_uploaded_seq,
                window: None,
            });
        }
        if let Some(reason) = mismatch_reason {
            if !main_uploaded {
                self.pixels.cancel_pending_commit();
            }
            log::debug!(
                "glyph-host: remote stream {} requesting full frame: {reason}",
                self.addr
            );
            self.request_full_once(reason);
        }
        (main_uploaded, overlay_uploaded)
    }

    /// Single-layer convenience wrapper for callers/tests uploading main-pane batches.
    #[cfg(test)]
    pub fn upload_batches_with(
        &mut self,
        upload: &mut dyn FnMut(u64, &PixelBatch) -> bool,
    ) -> bool {
        let mut fallback_tex = u64::MAX / 2;
        let (main, ov) = self.upload_batches_with_alloc(
            &mut || {
                let id = fallback_tex;
                fallback_tex += 1;
                id
            },
            upload,
        );
        main || ov
    }
}

impl SurfaceProvider for RemoteStreamProvider {
    fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    fn meta(&self) -> &SurfaceMeta {
        &self.meta
    }

    fn poll(&mut self, _dt_secs: f32) -> Vec<SurfaceMessage> {
        self.lifecycle
            .poll_lifecycle(self.surface_id, &self.meta, &mut self.pixels)
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        if self.lifecycle.is_closed() {
            return;
        }
        match msg {
            CompositorMessage::Configure { configure, .. } => {
                self.pixels.configure(&configure);
                self.last_configure_serial = configure.serial.0;
                if self.connected {
                    let (width, height) = self.pixels.expect_px();
                    self.send(RemotePacket::Configure {
                        serial: configure.serial.0,
                        width,
                        height,
                        scale_fp8: self.output_scale_fp8,
                    });
                }
            }
            CompositorMessage::Visibility { visible, .. } => {
                if !visible {
                    self.release_held_keys();
                    let _ = self.dismiss_grab_popups();
                }
                if self.last_visible_sent != Some(visible) {
                    self.last_visible_sent = Some(visible);
                    if self.connected {
                        self.send(RemotePacket::Visibility { visible });
                    }
                }
            }
            CompositorMessage::Input { event, .. } => {
                if !self.connected {
                    return;
                }
                let key_info = match &event {
                    SurfaceInput::Key {
                        key, code, pressed, ..
                    } => Some((
                        code.as_deref().unwrap_or(key.as_str()).to_owned(),
                        key.clone(),
                        code.clone(),
                        *pressed,
                    )),
                    _ => None,
                };
                if !self.send(RemotePacket::Input { event }) {
                    // Underlying transport already closed before `drain_client_events` ran.
                    self.held_keys.clear();
                    return;
                }
                if let Some((id, key, code, pressed)) = key_info {
                    if pressed {
                        if let Some(slot) = self.held_keys.iter_mut().find(|(k, _, _)| k == &id) {
                            slot.1 = key;
                            slot.2 = code;
                        } else {
                            self.held_keys.push((id, key, code));
                        }
                    } else {
                        self.held_keys.retain(|(k, _, _)| k != &id);
                    }
                }
            }
            CompositorMessage::CloseRequested { .. } => {
                self.release_held_keys();
                let _ = self.overlays.close_all();
                self.send(RemotePacket::Close);
                self.connected = false;
                self.lifecycle.mark_closed_by_compositor();
            }
            CompositorMessage::Focus { focused, .. } => {
                if !focused {
                    self.release_held_keys();
                    let _ = self.dismiss_grab_popups();
                }
                if self.last_focus_sent != Some(focused) {
                    self.last_focus_sent = Some(focused);
                    if self.connected {
                        self.send(RemotePacket::Focus { focused });
                    }
                }
            }
        }
    }

    /// Scale `expect_px` by `scale_fp8 / 256.0` (matching `WaylandSurfaceProvider::external_texture`)
    /// so a 2x Retina backing buffer (`scale_fp8 = 512`) fills 100% of its logical window instead
    /// of cropping to the top-left quadrant in `stage_quad.wgsl`.
    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        let mut desc = self.pixels.external_texture()?;
        let scale_fp8 = self.shown_scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8);
        if scale_fp8 == DEFAULT_SCALE_FP8 {
            return Some(desc);
        }
        let scale = f64::from(scale_fp8) / 256.0;
        let c = self.pixels.expect_px();
        if c.0 > 0 && c.1 > 0 {
            let px = |l: u32| {
                (f64::from(l) * scale)
                    .round()
                    .clamp(1.0, f64::from(u32::MAX)) as u32
            };
            desc.expect_px = (px(c.0), px(c.1));
        }
        Some(desc)
    }

    fn take_pixel_batches(&mut self) -> Vec<PixelBatch> {
        self.pending_batches.drain(..).collect()
    }

    fn set_target_pace_hz(&mut self, hz: u16) {
        if self.lifecycle.is_closed() || self.last_pace_hz_sent == Some(hz) {
            return;
        }
        self.last_pace_hz_sent = Some(hz);
        if self.connected {
            self.send(RemotePacket::SetPace { hz });
        }
    }

    fn set_scale_factor(&mut self, scale: f32) {
        RemoteStreamProvider::set_scale_factor(self, scale);
    }
}

#[cfg(test)]
mod verify_remote_keys;

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::sync::{mpsc, Mutex};
    use std::time::{Duration, Instant};

    use glyph_port::remote::{encode_rle4, read_packet, write_packet};
    use glyph_port::{
        FrameEncoding, Modifiers, PixelFormat, SurfaceInput, TileBatch, TileRect,
        DEFAULT_INFLIGHT_WINDOW_DESKTOP, MAX_RING_DIM, REMOTE_PROTOCOL_VERSION,
    };
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    impl RemoteStreamProvider {
        pub(crate) fn is_connected(&self) -> bool {
            self.connected && !self.lifecycle.is_closed()
        }
    }

    use super::super::terminal::{parse_remote_tty_target, DEFAULT_REMOTE_NAMESPACE};
    use super::*;

    #[test]
    fn remote_tty_targets_parse_and_refuse_unsafe_segments() {
        let t = parse_remote_tty_target("build-01").expect("bare host");
        assert_eq!(
            (t.host.as_str(), t.ns.as_str(), t.term_id.as_deref()),
            ("build-01", DEFAULT_REMOTE_NAMESPACE, None)
        );
        let t = parse_remote_tty_target(" box/rs-wall ").expect("host/ns");
        assert_eq!((t.host.as_str(), t.ns.as_str()), ("box", "rs-wall"));
        let t = parse_remote_tty_target("box/agents/agent-lead").expect("host/ns/id");
        assert_eq!(t.term_id.as_deref(), Some("agent-lead"));
        assert_eq!(t.label(), "box/agents/agent-lead");
        for bad in [
            "",
            "/",
            "box/",
            "/agents",
            "box//x",
            "box/agents/x/y",
            "-oProxyCommand=sh",
            "box/-ns",
            "box/agents/-id",
            "./agents",
            "box/..",
            "box/agents/.",
            "user@box",
            "box/ns;id",
            "box name",
            "box\nname",
        ] {
            assert!(
                parse_remote_tty_target(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(parse_remote_tty_target(&"a".repeat(65)).is_err());
    }

    /// Drive a provider against an in-process Unix-socket producer using the exact production
    /// `drain_client_events -> upload_batches_with -> poll` order (zero wall-clock sleeps).
    #[test]
    fn remote_stream_provider_end_to_end_over_unix_socket() {
        let dir = std::env::temp_dir().join(format!("glyph-host-rs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("r.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind");

        let producer = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            write_packet(
                &mut s,
                &RemotePacket::Hello {
                    version: REMOTE_PROTOCOL_VERSION,
                    meta: SurfaceMeta {
                        title: "remote plasma".to_owned(),
                        ..SurfaceMeta::default()
                    },
                    inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
                    max_dim: MAX_RING_DIM,
                },
            )
            .expect("hello");
            write_packet(&mut s, &RemotePacket::Ping { nonce: 5 }).expect("ping");
            write_packet(
                &mut s,
                &RemotePacket::TileBatch(TileBatch {
                    layer: 0,
                    batch_seq: 11,
                    surface_gen: 1,
                    ack_configure: 1,
                    surface_w: 2,
                    surface_h: 2,
                    scale_fp8: DEFAULT_SCALE_FP8,
                    format: PixelFormat::Bgra8,
                    color_space: ColorSpace::Srgb,
                    full_frame: true,
                    premultiplied: true,
                    rects: vec![TileRect {
                        x: 0,
                        y: 0,
                        w: 2,
                        h: 2,
                        codec: FrameEncoding::Rle4,
                        solid_fill: false,
                        payload: encode_rle4(&[10, 20, 30, 255].repeat(4)),
                    }],
                }),
            )
            .expect("batch");
            let mut got = Vec::new();
            while let Ok(p) = read_packet(&mut s) {
                let done = matches!(p, RemotePacket::Close);
                got.push(p);
                if done {
                    break;
                }
            }
            got
        });

        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().expect("wake lock").send(());
        });
        let addr = format!("unix:{}", path.display());
        let mut p =
            RemoteStreamProvider::connect(SurfaceId(70), 700, &addr, None, wake).expect("connect");
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(70),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 320.0,
                height: 240.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });

        let mut msgs = Vec::new();
        let mut uploaded_batches = Vec::new();
        while uploaded_batches.is_empty()
            || !msgs
                .iter()
                .any(|m| matches!(m, SurfaceMessage::UpdateMeta { .. }))
        {
            wake_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("remote stream event");
            p.drain_client_events();
            p.upload_batches_with(&mut |_, batch| {
                uploaded_batches.push(batch.clone());
                true
            });
            msgs.extend(p.poll(0.0));
        }
        assert!(p.is_connected());
        assert!(msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::UpdateMeta { title: Some(t), .. } if t == "remote plasma")));
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(1)),
                ..
            }
        )));
        assert_eq!(
            uploaded_batches[0].rects[0].data,
            [10, 20, 30, 255].repeat(4)
        );

        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(70),
            event: SurfaceInput::Key {
                key: "q".to_owned(),
                code: Some("KeyQ".to_owned()),
                text: Some("q".to_owned()),
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        });
        p.handle_message(CompositorMessage::CloseRequested {
            surface: SurfaceId(70),
        });
        let got = producer.join().expect("producer");
        assert!(got.contains(&RemotePacket::Configure {
            serial: 1,
            width: 320,
            height: 240,
            scale_fp8: DEFAULT_SCALE_FP8,
        }));
        assert!(got.contains(&RemotePacket::BatchAck {
            last_batch_seq: 11,
            window: None,
        }));
        assert!(got.contains(&RemotePacket::Pong { nonce: 5 }));
        assert!(got.iter().any(|p| matches!(p, RemotePacket::Input { .. })));
        assert_eq!(got.last(), Some(&RemotePacket::Close));
        drop(p);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Phase 2c Check (3) — `surface_gen` mismatch + Retina `2x` (`scale_fp8 = 512`):
    /// A stale patch from `surface_gen = 1` arriving after `surface_gen = 2` MUST be rejected
    /// without invoking GPU upload and MUST trigger `RequestFull`; `scale_fp8 = 512` MUST scale
    /// `ExternalTextureDesc::expect_px` to `2x` logical size (`2880x1800` for `1440x900`).
    #[test]
    fn stale_surface_gen_triggers_request_full_without_partial_upload_and_retina_scales_expect_px()
    {
        let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().expect("wake").send(());
        });

        let mut p = RemoteStreamProvider::from_unix_stream(
            SurfaceId(80),
            800,
            client_sock,
            "data.sock:peer/tiles".to_owned(),
            Some("retina".to_owned()),
            wake,
        )
        .expect("from_unix_stream");
        p.set_scale_factor(2.0);
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(80),
            configure: WindowConfigure {
                serial: ConfigureSerial(2),
                width: 1440.0,
                height: 900.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });

        // Producer sends a 2x Retina FULL_FRAME at surface_gen = 2 (2880x1800, scale_fp8 = 512),
        // followed by a stale patch with surface_gen = 1, and reads back RequestFull.
        let producer = std::thread::spawn(move || {
            server_sock
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            // 1. Authoritative FULL_FRAME at surface_gen = 2, scale_fp8 = 512 (2x Retina).
            write_packet(
                &mut server_sock,
                &RemotePacket::TileBatch(TileBatch {
                    layer: 0,
                    batch_seq: 1,
                    surface_gen: 2,
                    ack_configure: 2,
                    surface_w: 2880,
                    surface_h: 1800,
                    scale_fp8: 512,
                    format: PixelFormat::Bgra8,
                    color_space: ColorSpace::Srgb,
                    full_frame: true,
                    premultiplied: true,
                    rects: vec![TileRect {
                        x: 0,
                        y: 0,
                        w: 2880,
                        h: 1800,
                        codec: FrameEncoding::Raw,
                        solid_fill: true,
                        payload: vec![10, 20, 30, 255],
                    }],
                }),
            )
            .expect("full gen 2");

            // Wait until host sends BatchAck for batch 1 before sending stale gen 1 patch.
            let mut seen = Vec::new();
            loop {
                let pkt = read_packet(&mut server_sock).expect("read batch ack");
                let got_ack = matches!(
                    pkt,
                    RemotePacket::BatchAck {
                        last_batch_seq: 1,
                        ..
                    }
                );
                seen.push(pkt);
                if got_ack {
                    break;
                }
            }

            // 2. Stale patch from old surface_gen = 1!
            write_packet(
                &mut server_sock,
                &RemotePacket::TileBatch(TileBatch {
                    layer: 0,
                    batch_seq: 2,
                    surface_gen: 1,
                    ack_configure: 0,
                    surface_w: 2880,
                    surface_h: 1800,
                    scale_fp8: 512,
                    format: PixelFormat::Bgra8,
                    color_space: ColorSpace::Srgb,
                    full_frame: false,
                    premultiplied: true,
                    rects: vec![TileRect {
                        x: 0,
                        y: 0,
                        w: 64,
                        h: 64,
                        codec: FrameEncoding::Raw,
                        solid_fill: true,
                        payload: vec![255, 0, 0, 255],
                    }],
                }),
            )
            .expect("stale gen 1 patch");

            while let Ok(pkt) = read_packet(&mut server_sock) {
                let done = matches!(pkt, RemotePacket::Close);
                seen.push(pkt);
                if done {
                    break;
                }
            }
            seen
        });

        // Drive until batch 1 uploads.
        let mut upload_seqs = Vec::new();
        while upload_seqs.is_empty() {
            wake_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("wake batch 1");
            p.drain_client_events();
            p.upload_batches_with(&mut |_, b| {
                upload_seqs.push((b.batch_seq, b.surface_gen));
                true
            });
            let _ = p.poll(0.0);
        }
        assert_eq!(upload_seqs, vec![(1, 2)]);

        // Verify Retina 2x expect_px == (2880, 1800) for logical (1440, 900) at scale_fp8 = 512!
        let desc = p.external_texture().expect("presented texture");
        assert_eq!((desc.width, desc.height), (2880, 1800));
        assert_eq!(
            desc.expect_px,
            (2880, 1800),
            "scale_fp8 = 512 must scale 1440x900 logical configure to 2880x1800 physical expect_px"
        );

        // Wait for stale batch 2 to arrive, drain, and attempt upload.
        loop {
            wake_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("wake stale patch");
            p.drain_client_events();
            if p.pending_batch_count() > 0 {
                break;
            }
        }
        let uploaded = p.upload_batches_with(&mut |_, b| {
            upload_seqs.push((b.batch_seq, b.surface_gen));
            true
        });
        assert!(!uploaded, "stale surface_gen patch must NOT upload");
        assert_eq!(
            upload_seqs,
            vec![(1, 2)],
            "compositor upload callback must NEVER be invoked for stale surface_gen patch"
        );
        // No Commit emitted for rejected stale patch.
        assert!(p
            .poll(0.0)
            .into_iter()
            .all(|m| !matches!(m, SurfaceMessage::Commit { .. })));

        p.handle_message(CompositorMessage::CloseRequested {
            surface: SurfaceId(80),
        });
        let seen = producer.join().expect("producer");
        assert!(
            seen.iter().any(|pkt| matches!(
                pkt,
                RemotePacket::Configure {
                    serial: 2,
                    width: 1440,
                    height: 900,
                    scale_fp8: 512
                }
            )),
            "2x output must advertise scale_fp8 = 512 in Configure: {seen:?}"
        );
        assert!(
            seen.iter().any(|pkt| matches!(
                pkt,
                RemotePacket::RequestFull { reason } if reason.contains("surface_gen")
            )),
            "stale surface_gen must trigger RequestFull: {seen:?}"
        );
    }

    #[test]
    fn remote_stream_connect_failure_unregisters() {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().expect("wake lock").send(());
        });
        let missing =
            std::env::temp_dir().join(format!("glyph-host-missing-{}.sock", std::process::id()));
        let mut p = RemoteStreamProvider::connect(
            SurfaceId(71),
            701,
            &missing.display().to_string(),
            Some("gone".to_owned()),
            wake,
        )
        .expect("parse ok");
        let mut msgs = p.poll(0.0);
        assert!(matches!(msgs[0], SurfaceMessage::Register { .. }));
        if !msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Unregister { .. }))
        {
            wake_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("close event");
            p.drain_client_events();
            msgs.extend(p.poll(0.0));
        }
        assert!(msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Unregister { .. })));
        assert!(
            RemoteStreamProvider::connect(SurfaceId(72), 702, "bogus", None, Arc::new(|| {}))
                .is_err()
        );
    }

    #[test]
    fn remote_stream_releases_held_keys_on_blur_and_hide() {
        let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
        server_sock
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("timeout");
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().expect("wake").send(());
        });

        let mut p = RemoteStreamProvider::from_unix_stream(
            SurfaceId(90),
            900,
            client_sock,
            "unix:blur-test".to_owned(),
            Some("blur".to_owned()),
            wake,
        )
        .expect("from_unix_stream");
        // Wait for Connected event within a bounded deadline (safe under battery load).
        let connect_deadline = Instant::now() + Duration::from_secs(60);
        while !p.is_connected() {
            let remaining = connect_deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for RemoteStreamProvider to connect"
            );
            let _ = wake_rx.recv_timeout(remaining);
            let _ = p.drain_client_events();
        }

        // Use an in-band `SurfaceInput::Paste` barrier (FIFO on the `input` lane, which drains
        // strictly AFTER the `control` lane) so every prior `Visibility` and `Input` packet
        // reaches `server_sock` deterministically with zero races or sleeps.
        let mut barrier_seq = 0u64;
        let mut flush_packets = |provider: &mut RemoteStreamProvider,
                                 server: &mut UnixStream|
         -> Vec<RemotePacket> {
            barrier_seq += 1;
            let tag = format!("__barrier_{barrier_seq}__");
            provider.handle_message(CompositorMessage::Input {
                surface: SurfaceId(90),
                event: SurfaceInput::Paste(tag.clone()),
            });
            let mut pkts = Vec::new();
            loop {
                let pkt = read_packet(server).expect("read packet before barrier");
                if matches!(&pkt, RemotePacket::Input { event: SurfaceInput::Paste(s) } if s == &tag)
                {
                    break;
                }
                pkts.push(pkt);
            }
            pkts
        };

        // Press KeyA and KeyB, release KeyB normally, then blur -> only KeyA releases synthetically.
        let key_evt = |key: &str, code: &str, pressed: bool| CompositorMessage::Input {
            surface: SurfaceId(90),
            event: SurfaceInput::Key {
                key: key.to_owned(),
                code: Some(code.to_owned()),
                text: pressed.then(|| key.to_owned()),
                pressed,
                repeat: false,
                mods: Modifiers::default(),
            },
        };
        p.handle_message(key_evt("a", "KeyA", true));
        p.handle_message(key_evt("b", "KeyB", true));
        p.handle_message(key_evt("b", "KeyB", false));
        let _ = flush_packets(&mut p, &mut server_sock);

        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(90),
            focused: false,
        });
        let blur_pkts = flush_packets(&mut p, &mut server_sock);
        // `Focus` rides the control lane, which drains before the input lane, so the two may
        // arrive in either order; the producer releases its own held keys on `Focus(false)`.
        assert_eq!(
            blur_pkts.len(),
            2,
            "Focus(false) must release only still-held KeyA and forward Focus(false): {blur_pkts:?}"
        );
        assert!(blur_pkts.contains(&RemotePacket::Focus { focused: false }));
        assert!(
            blur_pkts.contains(&RemotePacket::Input {
                event: SurfaceInput::Key {
                    key: "a".to_owned(),
                    code: Some("KeyA".to_owned()),
                    text: None,
                    pressed: false,
                    repeat: false,
                    mods: Modifiers::default(),
                }
            }),
            "Focus(false) must synthetically release still-held KeyA: {blur_pkts:?}"
        );

        // Focus(true) forwards once; a repeat is deduplicated.
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(90),
            focused: true,
        });
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(90),
            focused: true,
        });
        assert_eq!(
            flush_packets(&mut p, &mut server_sock),
            vec![RemotePacket::Focus { focused: true }]
        );
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(90),
            focused: false,
        });
        assert_eq!(
            flush_packets(&mut p, &mut server_sock),
            vec![RemotePacket::Focus { focused: false }]
        );

        // Second Focus(false) emits zero duplicate key releases or Focus packets.
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(90),
            focused: false,
        });
        assert!(flush_packets(&mut p, &mut server_sock).is_empty());

        // Press KeyC then hide via Visibility(false) -> KeyC released + Visibility(false) forwarded.
        p.handle_message(key_evt("c", "KeyC", true));
        let _ = flush_packets(&mut p, &mut server_sock);
        p.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(90),
            visible: false,
        });
        let hide_pkts = flush_packets(&mut p, &mut server_sock);
        assert_eq!(
            hide_pkts.len(),
            2,
            "expected release + Visibility(false): {hide_pkts:?}"
        );
        assert!(
            hide_pkts.contains(&RemotePacket::Input {
                event: SurfaceInput::Key {
                    key: "c".to_owned(),
                    code: Some("KeyC".to_owned()),
                    text: None,
                    pressed: false,
                    repeat: false,
                    mods: Modifiers::default(),
                }
            }),
            "Visibility(false) must synthetically release held KeyC: {hide_pkts:?}"
        );
        assert!(
            hide_pkts.contains(&RemotePacket::Visibility { visible: false }),
            "Visibility(false) must still be forwarded to the remote peer: {hide_pkts:?}"
        );
    }
}
