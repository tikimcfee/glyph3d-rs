//! One guest toplevel as one Stage pane: its latest `wl_shm` frame, its
//! [`TileBatchSender`], and the configure / frame-callback bookkeeping between Stage and the
//! Wayland client. No I/O here: the daemon feeds events in and writes what comes out.
//!
//! Resize contract (`docs/app-protocol.md`): Stage's `Configure { serial }` becomes an
//! `xdg_toplevel.configure` at the logical size; once the client acks an xdg configure sent
//! after it, Stage's serial rides the next `TileBatch` as `ack_configure`, whatever size the
//! client committed (the client's committed size is authoritative).
//!
//! Frame callbacks pace the client by the stream: a committed frame's `wl_surface.frame`
//! callbacks are answered once its pixels left in a batch (or there was nothing to send), so a
//! full in-flight window or a hidden pane holds the client instead of queueing frames.
use std::time::Instant;

use glyph_port::remote::{
    DirtyRect, RemotePacket, TileBatch, TileBatchSender, DEFAULT_PACE_HZ, DEFAULT_SCALE_FP8,
    MAX_SCALE_FP8, MIN_SCALE_FP8, REMOTE_PROTOCOL_VERSION,
};
use glyph_port::{
    ColorSpace, ContentKind, OverlayPlacement, PixelFormat, SurfaceMeta, MAX_OVERLAYS_PER_PANE,
    MAX_OVERLAY_COORD, MAX_RING_DIM,
};
use glyph_wayland::{ShmFormat, ShmFrame, SurfaceKey, WaylandCommand};

/// One live `xdg_popup` anchored to a [`Pane`] (or nested inside another popup of the same pane).
#[derive(Debug)]
struct PopupEntry {
    overlay_id: u32,
    surface: SurfaceKey,
    parent: SurfaceKey,
    rect: (i32, i32, u32, u32),
    geometry: Option<(i32, i32, u32, u32)>,
    grab: bool,
    frame: Option<ShmFrame>,
    frame_owed: bool,
}

/// One toplevel's stream state, plus its open `xdg_popup` overlays.
pub struct Pane {
    pub key: SurfaceKey,
    pub title: String,
    pub app_id: String,
    inflight_window: u16,
    sender: Option<TileBatchSender>,
    frame: Option<ShmFrame>,
    window_geometry: Option<(i32, i32, u32, u32)>,
    popups: Vec<PopupEntry>,
    next_overlay_id: u32,
    /// Alternates popup vs main-pane priority in [`Self::try_emit`] so an animating popup cannot
    /// starve the main pane while freshly opened menus still emit on turn 1.
    prefer_popup: bool,
    /// Last Stage configure: `(serial, width px, height px, scale_fp8)`.
    stage: Option<(u64, u32, u32, u16)>,
    activated: bool,
    visible: bool,
    pace_hz: u16,
    /// A Stage serial sent to the client as an xdg configure, not yet acked by it.
    ack_owed: Option<u64>,
    /// A Stage serial the client acked, to ride the next batch.
    ack_ready: Option<u64>,
    frame_owed: bool,
}

fn format_of(f: ShmFormat) -> (PixelFormat, bool) {
    match f {
        ShmFormat::Argb8888 => (PixelFormat::Bgra8, true),
        ShmFormat::Xrgb8888 => (PixelFormat::Xrgb8, false),
    }
}

/// Buffer px per logical px in 8.8 fixed point, from a frame's committed logical size.
fn frame_scale_fp8(f: &ShmFrame, fallback: u16) -> u16 {
    match f.logical_size {
        Some((lw, _)) if lw > 0 => {
            let fp8 = (u64::from(f.width) * 256 + u64::from(lw) / 2) / u64::from(lw);
            u16::try_from(fp8)
                .unwrap_or(MAX_SCALE_FP8)
                .clamp(MIN_SCALE_FP8, MAX_SCALE_FP8)
        }
        _ => fallback,
    }
}

fn dims(f: &ShmFrame) -> Option<(u16, u16)> {
    if f.width == 0 || f.height == 0 || f.width > MAX_RING_DIM || f.height > MAX_RING_DIM {
        return None;
    }
    Some((u16::try_from(f.width).ok()?, u16::try_from(f.height).ok()?))
}

impl Pane {
    #[must_use]
    pub fn new(key: SurfaceKey, title: String, app_id: String, inflight_window: u16) -> Self {
        Self {
            key,
            title,
            app_id,
            inflight_window: inflight_window.max(1),
            sender: None,
            frame: None,
            window_geometry: None,
            popups: Vec::new(),
            next_overlay_id: 1,
            prefer_popup: true,
            stage: None,
            activated: false,
            visible: true,
            pace_hz: DEFAULT_PACE_HZ,
            ack_owed: None,
            ack_ready: None,
            frame_owed: false,
        }
    }

    /// The `Hello` that opens this pane's stream.
    #[must_use]
    pub fn hello(&self) -> RemotePacket {
        RemotePacket::Hello {
            version: REMOTE_PROTOCOL_VERSION,
            meta: SurfaceMeta {
                title: self.title.clone(),
                app_id: self.app_id.clone(),
                kind: ContentKind::ExternalTexture,
                ..SurfaceMeta::default()
            },
            inflight_window: self.inflight_window,
            max_dim: MAX_RING_DIM,
        }
    }

    /// A stream is attached (again): start over from a full frame of the latest pixels.
    pub fn attach(&mut self, now: Instant) {
        self.sender = None;
        self.ensure_sender(now);
    }

    /// The stream is gone: no sender until the next one.
    pub fn detach(&mut self) {
        self.sender = None;
    }

    fn ensure_sender(&mut self, now: Instant) {
        if self.sender.is_some() {
            return;
        }
        let Some(f) = &self.frame else { return };
        let Some((w, h)) = dims(f) else { return };
        let (format, premultiplied) = format_of(f.format);
        let fallback = self.stage.map_or(DEFAULT_SCALE_FP8, |s| s.3);
        let mut s = TileBatchSender::new(
            w,
            h,
            frame_scale_fp8(f, fallback),
            format,
            ColorSpace::Srgb,
            premultiplied,
            self.inflight_window,
            self.pace_hz,
            now,
        );
        if !self.visible {
            s.handle_control(&RemotePacket::Visibility { visible: false }, now);
        }
        // Re-register any already-committed popup layers so reconnects stream them immediately.
        for p in &self.popups {
            if let Some(pf) = p.frame.as_ref() {
                if let Some((pw, ph)) = dims(pf) {
                    let (pfmt, ppre) = format_of(pf.format);
                    let pscale = frame_scale_fp8(pf, fallback);
                    s.layer_reconfigure(p.overlay_id, pw, ph, pscale, pfmt, ColorSpace::Srgb, ppre);
                    s.layer_mark_full(p.overlay_id);
                }
            }
        }
        self.sender = Some(s);
        self.apply_ready_ack();
    }

    fn apply_ready_ack(&mut self) {
        let (Some(serial), Some(s)) = (self.ack_ready, self.sender.as_mut()) else {
            return;
        };
        self.ack_ready = None;
        // The sender carries it on its next batch; make sure there is one.
        s.handle_control(
            &RemotePacket::Configure {
                serial,
                width: 0,
                height: 0,
                scale_fp8: DEFAULT_SCALE_FP8,
            },
            Instant::now(),
        );
        if s.damage().is_empty() {
            s.mark_dirty(DirtyRect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            });
        }
    }

    /// The client committed `frame` (its damage per `ShmFrame::damage`).
    pub fn on_frame(&mut self, frame: ShmFrame, now: Instant) {
        self.frame_owed = true;
        let Some((w, h)) = dims(&frame) else {
            eprintln!(
                "glyph-guest-linuxd: {:?}: frame {}x{} outside 1..={MAX_RING_DIM}, not streamed",
                self.title, frame.width, frame.height
            );
            return;
        };
        if let Some(s) = self.sender.as_mut() {
            let (format, premultiplied) = format_of(frame.format);
            let scale = frame_scale_fp8(&frame, self.stage.map_or(DEFAULT_SCALE_FP8, |c| c.3));
            let before = s.surface_gen();
            s.reconfigure(w, h, scale, format, ColorSpace::Srgb, premultiplied, 0);
            if s.surface_gen() == before {
                for r in &frame.damage {
                    let c = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
                    s.mark_dirty(DirtyRect {
                        x: c(r.x),
                        y: c(r.y),
                        w: c(r.width),
                        h: c(r.height),
                    });
                }
            }
        }
        self.frame = Some(frame);
        self.ensure_sender(now);
    }

    /// A buffer-less commit asked for frame callbacks.
    pub fn on_frame_requested(&mut self) {
        self.frame_owed = true;
    }

    /// Stage's `Configure`: the xdg configure to send the client, at logical size.
    pub fn on_stage_configure(
        &mut self,
        serial: u64,
        width: u32,
        height: u32,
        scale_fp8: u16,
    ) -> Option<WaylandCommand> {
        if width == 0 || height == 0 {
            return None;
        }
        let scale_fp8 = scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8);
        self.stage = Some((serial, width, height, scale_fp8));
        if serial != 0 {
            self.ack_owed = Some(serial);
        }
        self.configure_cmd()
    }

    /// The scale Stage last configured, if any.
    #[must_use]
    pub fn stage_scale_fp8(&self) -> Option<u16> {
        self.stage.map(|s| s.3)
    }

    /// The current xdg configure (after a focus change or a client state request).
    #[must_use]
    pub fn configure_cmd(&self) -> Option<WaylandCommand> {
        let (_, w, h, scale) = self.stage?;
        let logical = |px: u32| ((u64::from(px) * 256) / u64::from(scale.max(1))).max(1);
        Some(WaylandCommand::ConfigureToplevel {
            surface: self.key,
            width: u32::try_from(logical(w)).unwrap_or(u32::MAX),
            height: u32::try_from(logical(h)).unwrap_or(u32::MAX),
            activated: self.activated,
            maximized: false,
            fullscreen: false,
            resizing: false,
        })
    }

    /// Keyboard focus changed: the xdg `activated` state follows it.
    pub fn set_activated(&mut self, activated: bool) -> Option<WaylandCommand> {
        if self.activated == activated {
            return None;
        }
        self.activated = activated;
        self.configure_cmd()
    }

    /// The client acked an xdg configure: the Stage serial it answers rides the next batch.
    pub fn on_client_ack(&mut self) {
        if let Some(serial) = self.ack_owed.take() {
            self.ack_ready = Some(serial);
            self.apply_ready_ack();
        }
    }

    /// `BatchAck`, `Visibility`, `SetPace`, `RequestFull` from Stage.
    pub fn on_control(&mut self, packet: &RemotePacket, now: Instant) {
        match packet {
            RemotePacket::Visibility { visible } => self.visible = *visible,
            RemotePacket::SetPace { hz } => self.pace_hz = *hz,
            _ => {}
        }
        if let Some(s) = self.sender.as_mut() {
            s.handle_control(packet, now);
        }
    }

    /// All surface keys owned by this pane (toplevel plus open popups).
    #[must_use]
    pub fn owned_surfaces(&self) -> Vec<SurfaceKey> {
        let mut out = Vec::with_capacity(1 + self.popups.len());
        out.push(self.key);
        out.extend(self.popups.iter().map(|p| p.surface));
        out
    }

    /// Surface keys of all open popups owned by this pane.
    #[must_use]
    pub fn popup_keys(&self) -> Vec<SurfaceKey> {
        self.popups.iter().map(|p| p.surface).collect()
    }

    /// Oldest grabbing popup surface to pass to `WaylandCommand::DismissPopup` (the compositor
    /// cascades dismissal top-down above it), if any popup currently grabs.
    #[must_use]
    pub fn oldest_grab_popup(&self) -> Option<SurfaceKey> {
        self.popups.iter().find(|p| p.grab).map(|p| p.surface)
    }

    /// Topmost grabbing popup surface (holding keyboard focus while active), if any.
    #[must_use]
    pub fn topmost_grab_popup(&self) -> Option<SurfaceKey> {
        self.popups.iter().rev().find(|p| p.grab).map(|p| p.surface)
    }

    fn alloc_overlay_id(&mut self) -> u32 {
        loop {
            let id = self.next_overlay_id;
            self.next_overlay_id = self.next_overlay_id.wrapping_add(1).max(1);
            if id != 0 && !self.popups.iter().any(|p| p.overlay_id == id) {
                return id;
            }
        }
    }

    fn geometry_origin(&self, k: SurfaceKey, depth: u8) -> (f64, f64) {
        if k == self.key {
            return self
                .window_geometry
                .map_or((0.0, 0.0), |g| (f64::from(g.0), f64::from(g.1)));
        }
        if depth >= 16 {
            return (0.0, 0.0);
        }
        let Some(p) = self.popups.iter().find(|p| p.surface == k) else {
            return (0.0, 0.0);
        };
        let parent = self.geometry_origin(p.parent, depth + 1);
        (
            parent.0 + f64::from(p.rect.0),
            parent.1 + f64::from(p.rect.1),
        )
    }

    fn popup_buffer_origin(&self, p: &PopupEntry) -> (f64, f64) {
        let parent = self.geometry_origin(p.parent, 1);
        let g = p
            .geometry
            .map_or((0.0, 0.0), |g| (f64::from(g.0), f64::from(g.1)));
        (
            parent.0 + f64::from(p.rect.0) - g.0,
            parent.1 + f64::from(p.rect.1) - g.1,
        )
    }

    fn popup_logical_size(p: &PopupEntry) -> (f32, f32) {
        if let Some(f) = p.frame.as_ref() {
            let (lw, lh) = f.logical_size.unwrap_or((f.width, f.height));
            return (lw.max(1) as f32, lh.max(1) as f32);
        }
        (p.rect.2.max(1) as f32, p.rect.3.max(1) as f32)
    }

    fn placement_for(&self, idx: usize) -> Option<OverlayPlacement> {
        let p = self.popups.get(idx)?;
        let buf = self.popup_buffer_origin(p);
        let (w, h) = Self::popup_logical_size(p);
        let max_coord = f64::from(MAX_OVERLAY_COORD);
        let clamp_coord = |v: f64| v.round().clamp(-max_coord, max_coord) as i32;
        let clamp_dim = |v: f32| v.round().clamp(1.0, MAX_RING_DIM as f32) as i32;
        Some(OverlayPlacement {
            id: p.overlay_id,
            rect: [
                clamp_coord(buf.0),
                clamp_coord(buf.1),
                clamp_dim(w),
                clamp_dim(h),
            ],
            z: 1000 + idx as i32,
            clipped: false,
            grab: p.grab,
        })
    }

    /// Snapshot of all active popup [`OverlayPlacement`]s in bottom-to-top stacking order (used
    /// when replaying state onto a freshly attached stream).
    #[must_use]
    pub fn overlay_placements(&self) -> Vec<OverlayPlacement> {
        (0..self.popups.len())
            .filter_map(|i| self.placement_for(i))
            .collect()
    }

    /// Register a new `xdg_popup`. Returns `None` if [`MAX_OVERLAYS_PER_PANE`] is already reached
    /// (caller should dismiss `surface`).
    pub fn popup_opened(
        &mut self,
        surface: SurfaceKey,
        parent: SurfaceKey,
        rect: (i32, i32, u32, u32),
        grab: bool,
    ) -> Option<OverlayPlacement> {
        if let Some(idx) = self.popups.iter().position(|p| p.surface == surface) {
            let p = &mut self.popups[idx];
            p.parent = parent;
            p.rect = rect;
            p.grab = grab;
            return self.placement_for(idx);
        }
        if self.popups.len() >= MAX_OVERLAYS_PER_PANE {
            return None;
        }
        let overlay_id = self.alloc_overlay_id();
        self.popups.push(PopupEntry {
            overlay_id,
            surface,
            parent,
            rect,
            geometry: None,
            grab,
            frame: None,
            frame_owed: false,
        });
        self.placement_for(self.popups.len() - 1)
    }

    /// Reposition an existing popup and return updated placements for it and any descendants.
    pub fn popup_moved(
        &mut self,
        surface: SurfaceKey,
        rect: (i32, i32, u32, u32),
    ) -> Vec<OverlayPlacement> {
        let Some(idx) = self.popups.iter().position(|p| p.surface == surface) else {
            return Vec::new();
        };
        self.popups[idx].rect = rect;
        self.placements_in_subtree(surface)
    }

    /// Update `xdg_surface.set_window_geometry` for the toplevel or a popup and return updated
    /// placements for any affected popups.
    pub fn on_window_geometry(
        &mut self,
        surface: SurfaceKey,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Vec<OverlayPlacement> {
        let geo = (x, y, width, height);
        if surface == self.key {
            if self.window_geometry == Some(geo) {
                return Vec::new();
            }
            self.window_geometry = Some(geo);
            return self.overlay_placements();
        }
        if let Some(p) = self.popups.iter_mut().find(|p| p.surface == surface) {
            if p.geometry == Some(geo) {
                return Vec::new();
            }
            p.geometry = Some(geo);
            return self.placements_in_subtree(surface);
        }
        Vec::new()
    }

    fn subtree_keys(&self, root: SurfaceKey) -> Vec<SurfaceKey> {
        let mut keys = vec![root];
        let mut i = 0;
        while let Some(&cur) = keys.get(i) {
            for p in &self.popups {
                if p.parent == cur && !keys.contains(&p.surface) {
                    keys.push(p.surface);
                }
            }
            i += 1;
        }
        keys
    }

    fn placements_in_subtree(&self, root: SurfaceKey) -> Vec<OverlayPlacement> {
        let affected = self.subtree_keys(root);
        (0..self.popups.len())
            .filter(|&idx| affected.contains(&self.popups[idx].surface))
            .filter_map(|idx| self.placement_for(idx))
            .collect()
    }

    /// Cascade-close `surface` and any nested child popups anchored to it, removing their layers
    /// from [`TileBatchSender`] and returning all closed `(SurfaceKey, overlay_id)` pairs.
    pub fn popup_closed(&mut self, surface: SurfaceKey) -> Vec<(SurfaceKey, u32)> {
        let gone_keys = self.subtree_keys(surface);
        let mut removed = Vec::new();
        self.popups.retain(|p| {
            if gone_keys.contains(&p.surface) {
                removed.push((p.surface, p.overlay_id));
                false
            } else {
                true
            }
        });
        if let Some(s) = self.sender.as_mut() {
            for &(_, ov_id) in &removed {
                s.layer_remove(ov_id);
            }
        }
        removed
    }

    /// Commit a new `wl_shm` frame for popup `surface`. Returns `Some(OverlayPlacement)` if the
    /// popup's logical size changed so the caller can emit `UpsertOverlay` before its pixels.
    pub fn on_popup_frame(
        &mut self,
        surface: SurfaceKey,
        frame: ShmFrame,
        now: Instant,
    ) -> Option<OverlayPlacement> {
        let idx = self.popups.iter().position(|p| p.surface == surface)?;
        let prev_size = Self::popup_logical_size(&self.popups[idx]);
        self.popups[idx].frame_owed = true;
        let (w, h) = dims(&frame)?;
        let overlay_id = self.popups[idx].overlay_id;
        let fallback = self.stage.map_or(DEFAULT_SCALE_FP8, |c| c.3);
        let (format, premultiplied) = format_of(frame.format);
        let scale = frame_scale_fp8(&frame, fallback);
        if let Some(s) = self.sender.as_mut() {
            let changed = s.layer_reconfigure(
                overlay_id,
                w,
                h,
                scale,
                format,
                ColorSpace::Srgb,
                premultiplied,
            );
            if !changed {
                for r in &frame.damage {
                    let c = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
                    s.layer_mark_dirty(
                        overlay_id,
                        DirtyRect {
                            x: c(r.x),
                            y: c(r.y),
                            w: c(r.width),
                            h: c(r.height),
                        },
                    );
                }
            }
        }
        self.popups[idx].frame = Some(frame);
        self.ensure_sender(now);
        let new_size = Self::popup_logical_size(&self.popups[idx]);
        ((new_size.0 - prev_size.0).abs() > 0.5 || (new_size.1 - prev_size.1).abs() > 0.5)
            .then(|| self.placement_for(idx))
            .flatten()
    }

    /// A buffer-less commit on a popup asked for frame callbacks.
    pub fn on_popup_frame_requested(&mut self, surface: SurfaceKey) {
        if let Some(p) = self.popups.iter_mut().find(|p| p.surface == surface) {
            p.frame_owed = true;
        }
    }

    /// Resolve pane content-local `(x, y)` against open popups (topmost first) and the toplevel,
    /// returning `(target_surface, surface_local_x, surface_local_y, is_popup)`.
    #[must_use]
    pub fn pointer_target_at(&self, x: f32, y: f32) -> (SurfaceKey, f32, f32, bool) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        for p in self.popups.iter().rev() {
            let geo = self.geometry_origin(p.surface, 0);
            let (gw, gh) = p
                .geometry
                .filter(|g| g.2 > 0 && g.3 > 0)
                .map_or((p.rect.2, p.rect.3), |g| (g.2, g.3));
            if xf >= geo.0
                && yf >= geo.1
                && xf < geo.0 + f64::from(gw.max(1))
                && yf < geo.1 + f64::from(gh.max(1))
            {
                let buf = self.popup_buffer_origin(p);
                return (p.surface, (xf - buf.0) as f32, (yf - buf.1) as f32, true);
            }
        }
        (self.key, x, y, false)
    }

    /// The next batch to send (alternating popup and main-pane priority when both are damaged so
    /// menus emit promptly without letting an animating popup starve the main pane), if window and
    /// pace allow.
    ///
    /// # Errors
    /// When the stored frame does not match the sender's surface (a bug, logged by the caller).
    pub fn try_emit(&mut self, now: Instant) -> Result<Option<TileBatch>, String> {
        let Some(s) = self.sender.as_mut() else {
            return Ok(None);
        };
        let try_popup =
            |s: &mut TileBatchSender, popups: &[PopupEntry]| -> Result<Option<TileBatch>, String> {
                for p in popups {
                    if s.layer_has_damage(p.overlay_id) {
                        if let Some(f) = p.frame.as_ref() {
                            return s.emit_layer_from_framebuffer(
                                p.overlay_id,
                                &f.data,
                                f.stride as usize,
                                now,
                            );
                        }
                    }
                }
                Ok(None)
            };
        let try_main = |s: &mut TileBatchSender,
                        frame: Option<&ShmFrame>|
         -> Result<Option<TileBatch>, String> {
            let Some(f) = frame else {
                return Ok(None);
            };
            s.emit_from_framebuffer(&f.data, f.stride as usize, now)
        };
        let first_popup = self.prefer_popup;
        if first_popup {
            if let Some(batch) = try_popup(s, &self.popups)? {
                self.prefer_popup = false;
                return Ok(Some(batch));
            }
            if let Some(batch) = try_main(s, self.frame.as_ref())? {
                self.prefer_popup = true;
                return Ok(Some(batch));
            }
        } else {
            if let Some(batch) = try_main(s, self.frame.as_ref())? {
                self.prefer_popup = true;
                return Ok(Some(batch));
            }
            if let Some(batch) = try_popup(s, &self.popups)? {
                self.prefer_popup = false;
                return Ok(Some(batch));
            }
        }
        Ok(None)
    }

    /// Whether the main toplevel's frame callbacks are due.
    #[cfg(test)]
    pub fn take_frame_done(&mut self) -> bool {
        let idle = self.sender.as_ref().is_some_and(|s| s.damage().is_empty());
        if self.frame_owed && self.visible && idle {
            self.frame_owed = false;
            return true;
        }
        false
    }

    /// Surfaces (toplevel and any open popups) whose frame callbacks are due: committed,
    /// visible, and their layer pixels left (or there was nothing left to send).
    pub fn take_frame_done_surfaces(&mut self) -> Vec<SurfaceKey> {
        let mut out = Vec::new();
        if !self.visible {
            return out;
        }
        let Some(s) = self.sender.as_ref() else {
            return out;
        };
        if self.frame_owed && s.damage().is_empty() {
            self.frame_owed = false;
            out.push(self.key);
        }
        for p in &mut self.popups {
            if p.frame_owed && !s.layer_has_damage(p.overlay_id) {
                p.frame_owed = false;
                out.push(p.surface);
            }
        }
        out
    }

    /// Whether this pane (main layer or any popup layer) waits only for a pace token (damage,
    /// visible, window open): the daemon wakes after one pace interval to emit it.
    #[must_use]
    pub fn paced(&self) -> Option<u16> {
        let s = self.sender.as_ref()?;
        (s.visible() && s.any_damage() && s.available_window() > 0).then_some(self.pace_hz.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_wayland::{ClientId, DamageRect};

    fn frame(w: u32, h: u32, damage: Vec<DamageRect>) -> ShmFrame {
        ShmFrame {
            width: w,
            height: h,
            stride: w * 4,
            format: ShmFormat::Xrgb8888,
            data: vec![0x55; (w * h * 4) as usize],
            logical_size: Some((w / 2, h / 2)),
            src_crop: None,
            input_region: None,
            damage,
        }
    }

    fn pane() -> Pane {
        Pane::new(
            SurfaceKey {
                client: ClientId(1),
                object_id: 3,
            },
            "t".into(),
            "a".into(),
            1,
        )
    }

    #[test]
    fn stage_serial_rides_the_first_batch_after_the_client_acks() {
        let now = Instant::now();
        let mut p = pane();
        let cmd = p.on_stage_configure(9, 200, 100, 512).expect("configure");
        assert!(matches!(
            cmd,
            WaylandCommand::ConfigureToplevel {
                width: 100,
                height: 50,
                ..
            }
        ));
        p.attach(now);
        p.on_frame(frame(64, 32, vec![]), now);
        let b = p.try_emit(now).unwrap().expect("first full batch");
        assert!(b.full_frame);
        assert_eq!(b.ack_configure, 0, "client has not acked yet");
        assert_eq!(b.scale_fp8, 512);
        assert!(p.take_frame_done());

        p.on_client_ack();
        p.on_control(
            &RemotePacket::BatchAck {
                last_batch_seq: b.batch_seq,
                window: None,
            },
            now,
        );
        // Same size, empty damage: the ack still goes out (a 1x1 rect).
        p.on_frame(frame(64, 32, vec![]), now);
        let b = p.try_emit(now).unwrap().expect("ack batch");
        assert_eq!(b.ack_configure, 9);
        assert!(!b.full_frame);
    }

    #[test]
    fn full_window_or_hidden_pane_holds_frame_callbacks() {
        let now = Instant::now();
        let mut p = pane();
        p.attach(now);
        p.on_frame(frame(8, 8, vec![]), now);
        let b = p.try_emit(now).unwrap().expect("batch");
        assert!(p.take_frame_done());
        let d = vec![DamageRect {
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        }];
        p.on_frame(frame(8, 8, d.clone()), now);
        assert!(p.try_emit(now).unwrap().is_none(), "window of 1 is full");
        assert!(!p.take_frame_done(), "held until the batch leaves");
        p.on_control(
            &RemotePacket::BatchAck {
                last_batch_seq: b.batch_seq,
                window: None,
            },
            now,
        );
        let b2 = p.try_emit(now).unwrap().expect("after ack");
        assert_eq!(
            (b2.rects[0].x, b2.rects[0].y, b2.rects[0].w, b2.rects[0].h),
            (1, 1, 2, 2)
        );
        assert!(p.take_frame_done());

        p.on_control(&RemotePacket::Visibility { visible: false }, now);
        p.on_frame(frame(8, 8, d), now);
        assert!(p.try_emit(now).unwrap().is_none());
        assert!(!p.take_frame_done(), "hidden panes do not animate");
    }

    #[test]
    fn pane_popup_lifecycle_geometry_multilayer_emit_and_cascade_close() {
        let now = Instant::now();
        let mut p = pane();
        p.attach(now);
        p.on_frame(frame(64, 64, vec![]), now);
        let main_b = p.try_emit(now).unwrap().expect("main full");
        assert_eq!(main_b.layer, 0);
        assert_eq!(p.take_frame_done_surfaces(), vec![p.key]);
        p.on_control(
            &RemotePacket::BatchAck {
                last_batch_seq: main_b.batch_seq,
                window: None,
            },
            now,
        );

        // Toplevel CSD window geometry offsets popup placement by (+10, +8).
        let _ = p.on_window_geometry(p.key, 10, 8, 32, 32);
        let pop1 = SurfaceKey {
            client: ClientId(1),
            object_id: 20,
        };
        let pop2 = SurfaceKey {
            client: ClientId(1),
            object_id: 21,
        };
        let ov1 = p
            .popup_opened(pop1, p.key, (5, 12, 40, 30), true)
            .expect("popup 1");
        assert_eq!(ov1.rect, [15, 20, 40, 30]);
        assert!(ov1.grab && !ov1.clipped);

        // Nested child popup anchored to pop1 inherits pop1's origin.
        let ov2 = p
            .popup_opened(pop2, pop1, (10, 5, 24, 16), true)
            .expect("popup 2");
        assert_eq!(ov2.rect, [25, 25, 24, 16]);
        assert_eq!(p.oldest_grab_popup(), Some(pop1));
        assert_eq!(p.topmost_grab_popup(), Some(pop2));

        // Hit testing hits topmost nested popup first with popup-local coordinates.
        assert_eq!(p.pointer_target_at(27.0, 28.0), (pop2, 2.0, 3.0, true));
        assert_eq!(p.pointer_target_at(16.0, 21.0), (pop1, 1.0, 1.0, true));
        assert_eq!(p.pointer_target_at(2.0, 2.0), (p.key, 2.0, 2.0, false));

        // Committing popup 1 pixels emits a non-zero layer TileBatch ahead of main-pane frames
        // and answers popup 1's frame callback once emitted.
        let _ = p.on_popup_frame(pop1, frame(40, 30, vec![]), now);
        let pop_b = p.try_emit(now).unwrap().expect("popup batch");
        assert_eq!(pop_b.layer, ov1.id);
        assert!(pop_b.full_frame);
        assert_eq!(pop_b.ack_configure, 0);
        assert_eq!(p.take_frame_done_surfaces(), vec![pop1]);

        // Closing pop1 cascades to nested child pop2 and clears both overlay layers.
        let closed = p.popup_closed(pop1);
        assert_eq!(closed, vec![(pop1, ov1.id), (pop2, ov2.id)]);
        assert!(p.overlay_placements().is_empty());
        assert_eq!(p.oldest_grab_popup(), None);
    }
}
