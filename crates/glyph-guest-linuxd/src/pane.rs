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
use glyph_port::{ColorSpace, ContentKind, PixelFormat, SurfaceMeta, MAX_RING_DIM};
use glyph_wayland::{ShmFormat, ShmFrame, SurfaceKey, WaylandCommand};

/// One toplevel's stream state.
pub struct Pane {
    pub key: SurfaceKey,
    pub title: String,
    pub app_id: String,
    inflight_window: u16,
    sender: Option<TileBatchSender>,
    frame: Option<ShmFrame>,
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

    /// The next batch to send, if the sender has damage, window and a pace token.
    ///
    /// # Errors
    /// When the stored frame does not match the sender's surface (a bug, logged by the caller).
    pub fn try_emit(&mut self, now: Instant) -> Result<Option<TileBatch>, String> {
        let (Some(s), Some(f)) = (self.sender.as_mut(), self.frame.as_ref()) else {
            return Ok(None);
        };
        s.emit_from_framebuffer(&f.data, f.stride as usize, now)
    }

    /// Whether the client's frame callbacks are due: a frame was committed, the pane is
    /// visible, and its pixels left (or there was nothing to send).
    pub fn take_frame_done(&mut self) -> bool {
        let idle = self.sender.as_ref().is_some_and(|s| s.damage().is_empty());
        if self.frame_owed && self.visible && idle {
            self.frame_owed = false;
            return true;
        }
        false
    }

    /// Whether this pane waits only for a pace token (damage, visible, window open): the
    /// daemon wakes after one pace interval to emit it.
    #[must_use]
    pub fn paced(&self) -> Option<u16> {
        let s = self.sender.as_ref()?;
        (s.visible() && !s.damage().is_empty() && s.available_window() > 0)
            .then_some(self.pace_hz.max(1))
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
}
