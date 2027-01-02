//! [`WaylandSurfaceProvider`]: toplevel lifecycle, Wayland event dispatch, and [`SurfaceProvider`]
//! trait implementation.

use super::*;

/// One nested Wayland toplevel presented as an [`ContentKind::ExternalTexture`] surface, with
/// its popups and subsurfaces as [`SurfaceOverlay`]s.
///
/// DMA-BUF buffer contract: every received DMA-BUF frame (the toplevel's and each child's) is
/// answered exactly once with [`WaylandCommand::BufferDone`]:
/// - Immediately via [`Self::take_commands`] if superseded before upload or if GPU import failed.
/// - Deferred via [`Self::take_retired_buffers`] (emitted by `StageApp` only after
///   `gpu.queue.on_submitted_work_done`) once a previously displayed buffer is replaced or closed,
///   so GPU reads never race client writes.
pub struct WaylandSurfaceProvider {
    pub(super) surface_id: SurfaceId,
    pub(super) key: SurfaceKey,
    pub(super) meta: SurfaceMeta,
    pub(super) pixels: PixelSurface,
    pub(super) outbox: Vec<WaylandCommand>,
    /// Previously displayed DMA-BUFs awaiting GPU work completion before sending `BufferDone`.
    pub(super) retired_buffers: Vec<(SurfaceKey, u32, u64)>,
    pub(super) epoch: Instant,
    pub(super) last_configure: Option<WindowConfigure>,
    pub(super) window_geometry: Option<(i32, i32, u32, u32)>,
    pub(super) geo_origin: (f64, f64),
    /// [`FrameMeta`] of the toplevel's pending and in-flight `wl_shm` frame, pending and
    /// in-flight DMA-BUF, and the frame its texture shows.
    pub(super) shm_pending_meta: Option<FrameMeta>,
    pub(super) shm_in_flight_meta: Option<FrameMeta>,
    pub(super) gpu_pending_meta: Option<FrameMeta>,
    pub(super) gpu_in_flight_meta: Option<FrameMeta>,
    pub(super) shown_meta: Option<FrameMeta>,
    /// The toplevel's latest committed input region.
    pub(super) input_region: Option<Vec<InputRegionOp>>,
    pub(super) frame_requested: bool,
    pub(super) focused: bool,
    /// The surface (toplevel or popup) the pointer is on.
    pub(super) pointer_target: Option<SurfaceKey>,
    /// The surface (toplevel or grabbing popup) holding keyboard focus.
    pub(super) kb_target: Option<SurfaceKey>,
    /// Buttons whose press dismissed a popup: their release is swallowed too.
    pub(super) swallowed_buttons: HashSet<u32>,
    /// Mouse buttons currently depressed inside this window (implicit Wayland pointer grab).
    pub(super) buttons_down: HashSet<u32>,
    pub(super) keys_down: HashSet<u32>,
    pub(super) lifecycle: SurfaceLifecycle,
    pub(super) gpu_pending: Option<(GpuSurfaceHandle, DmabufRef)>,
    pub(super) gpu_in_flight: Option<DmabufRef>,
    pub(super) gpu_displayed: Option<DmabufRef>,
    pub(super) dmabuf_frames_presented: u64,
    pub(super) shm_frames_presented: u64,
    /// Subsurface stacks per parent (the toplevel, a popup or a subsurface).
    pub(super) trees: HashMap<SurfaceKey, SubsurfaceStack>,
    pub(super) children: HashMap<SurfaceKey, ChildSurface>,
    /// Open popups, oldest first (the last is topmost).
    pub(super) popups: Vec<(SurfaceKey, PopupState)>,
    pub(super) stale_textures: Vec<u64>,
}

impl WaylandSurfaceProvider {
    #[must_use]
    pub fn new(
        surface_id: SurfaceId,
        key: SurfaceKey,
        texture_id: u64,
        title: String,
        app_id: String,
        epoch: Instant,
    ) -> Self {
        let title = if title.trim().is_empty() {
            if app_id.trim().is_empty() {
                format!("wayland-{}", key.object_id)
            } else {
                app_id.clone()
            }
        } else {
            title
        };
        Self {
            surface_id,
            key,
            meta: SurfaceMeta {
                title,
                app_id: if app_id.is_empty() {
                    "glyph.wayland".to_owned()
                } else {
                    app_id
                },
                kind: ContentKind::ExternalTexture,
                constraints: SizeConstraints::default(),
                initial_depth: 0.0,
                takes_key_focus: true,
            },
            pixels: PixelSurface::new(texture_id, AckMode::NextFrame),
            outbox: Vec::new(),
            retired_buffers: Vec::new(),
            epoch,
            last_configure: None,
            window_geometry: None,
            geo_origin: (0.0, 0.0),
            shm_pending_meta: None,
            shm_in_flight_meta: None,
            gpu_pending_meta: None,
            gpu_in_flight_meta: None,
            shown_meta: None,
            input_region: None,
            frame_requested: false,
            focused: false,
            pointer_target: None,
            kb_target: None,
            swallowed_buttons: HashSet::new(),
            buttons_down: HashSet::new(),
            keys_down: HashSet::new(),
            lifecycle: SurfaceLifecycle::new(),
            gpu_pending: None,
            gpu_in_flight: None,
            gpu_displayed: None,
            dmabuf_frames_presented: 0,
            shm_frames_presented: 0,
            trees: HashMap::new(),
            children: HashMap::new(),
            popups: Vec::new(),
            stale_textures: Vec::new(),
        }
    }

    #[must_use]
    pub fn client_id(&self) -> ClientId {
        self.key.client
    }

    #[must_use]
    pub fn pixels(&self) -> &PixelSurface {
        &self.pixels
    }

    pub fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.lifecycle.is_closed()
    }

    /// DMA-BUF frames of the toplevel reported presented (diagnostics and smokes).
    #[must_use]
    pub fn dmabuf_frames_presented(&self) -> u64 {
        self.dmabuf_frames_presented
    }

    /// `wl_shm` frames of the toplevel reported presented (diagnostics and stage metrics).
    #[must_use]
    pub fn shm_frames_presented(&self) -> u64 {
        self.shm_frames_presented
    }

    /// Returns `true` (and clears the flag) if the client committed a frame callback without a buffer.
    pub fn take_frame_requested(&mut self) -> bool {
        std::mem::take(&mut self.frame_requested)
    }

    /// Request a graceful close via `xdg_toplevel.close` without immediately marking the surface
    /// closed (so a client showing a "Save changes?" dialog stays visible and interactive).
    pub fn request_graceful_close(&mut self) {
        if !self.lifecycle.is_closed() {
            self.outbox
                .push(WaylandCommand::CloseToplevel { surface: self.key });
        }
    }

    pub(super) fn now_ms(&self) -> u32 {
        (self.epoch.elapsed().as_millis() & u128::from(u32::MAX)) as u32
    }

    /// Commands queued for the Wayland server since the last call.
    pub fn take_commands(&mut self) -> Vec<WaylandCommand> {
        std::mem::take(&mut self.outbox)
    }

    /// Previously displayed DMA-BUF `(surface, buffer_id, commit_id)`s awaiting GPU completion
    /// (`queue.on_submitted_work_done`) before `WaylandCommand::BufferDone` is sent.
    pub fn take_retired_buffers(&mut self) -> Vec<(SurfaceKey, u32, u64)> {
        std::mem::take(&mut self.retired_buffers)
    }

    /// Queue `wl_surface.frame` completion after a rendered frame that drew this surface: the
    /// toplevel (whose subsurface tree the server completes with it) and every open popup.
    pub fn frame_done(&mut self, time_ms: u32) {
        if self.lifecycle.is_closed() {
            return;
        }
        self.outbox.push(WaylandCommand::FrameDone {
            surface: self.key,
            time_ms,
        });
        for (k, _) in &self.popups {
            self.outbox.push(WaylandCommand::FrameDone {
                surface: *k,
                time_ms,
            });
        }
    }

    /// The toplevel is gone server-side: unregister on the next poll; the only commands still
    /// sent are the releases of held DMA-BUFs.
    pub fn mark_closed(&mut self) {
        if !self.lifecycle.is_closed() {
            self.lifecycle.mark_closed();
            self.release_all();
        }
    }

    /// Apply one event from the server for this toplevel or one of its popups or subsurfaces.
    pub fn handle_wayland_event(&mut self, ev: WaylandEvent) {
        match ev {
            WaylandEvent::ToplevelNew { title, app_id, .. } => {
                if !title.trim().is_empty() && title != self.meta.title {
                    self.meta.title = title;
                    self.lifecycle.mark_title_dirty();
                }
                if !app_id.is_empty() && app_id != self.meta.app_id {
                    self.meta.app_id = app_id;
                    self.lifecycle.mark_app_id_dirty();
                }
            }
            WaylandEvent::ToplevelTitle { title, .. } => {
                if title != self.meta.title {
                    self.meta.title = title;
                    self.lifecycle.mark_title_dirty();
                }
            }
            WaylandEvent::ToplevelAppId { app_id, .. } => {
                if app_id != self.meta.app_id {
                    self.meta.app_id = app_id;
                    self.lifecycle.mark_app_id_dirty();
                }
            }
            WaylandEvent::ToplevelLimits {
                min_size, max_size, ..
            } => self.set_limits(min_size, max_size),
            WaylandEvent::WindowGeometry {
                surface,
                x,
                y,
                width,
                height,
            } => self.window_geometry(surface, x, y, width, height),
            WaylandEvent::FrameRequested { .. } => {
                self.frame_requested = true;
            }
            WaylandEvent::AckConfigure { .. } => {}
            WaylandEvent::CommitShm { surface, frame } if surface != self.key => {
                self.child_shm(surface, frame);
            }
            WaylandEvent::CommitShm { frame, .. } => self.toplevel_shm(frame),
            #[cfg(target_os = "linux")]
            WaylandEvent::CommitDmabuf { surface, frame } => self.commit_dmabuf(surface, frame),
            #[cfg(not(target_os = "linux"))]
            WaylandEvent::CommitDmabuf { .. } => {}
            WaylandEvent::SurfaceState {
                surface,
                logical_size,
                src_crop,
                input_region,
            } => self.surface_state(surface, logical_size, src_crop, input_region),
            WaylandEvent::PopupNew {
                surface,
                parent,
                x,
                y,
                width,
                height,
                grab,
            } => self.popup_opened(
                surface,
                PopupState {
                    parent,
                    rect: (x, y, width, height),
                    grab,
                    geometry: None,
                },
            ),
            WaylandEvent::PopupMoved {
                surface,
                x,
                y,
                width,
                height,
            } => {
                if let Some((_, p)) = self.popups.iter_mut().find(|(k, _)| *k == surface) {
                    p.rect = (x, y, width, height);
                }
            }
            WaylandEvent::PopupClosed { surface } => self.popup_closed(surface),
            WaylandEvent::SubsurfaceTree { parent, stack } => self.tree_changed(parent, stack),
            WaylandEvent::Mapped { .. } | WaylandEvent::Unmapped { .. } => {}
            WaylandEvent::ToplevelClosed { .. } | WaylandEvent::ClientDisconnected { .. } => {
                self.mark_closed();
            }
            WaylandEvent::SelectionChanged { .. }
            | WaylandEvent::CursorShape { .. }
            | WaylandEvent::CursorSurface { .. }
            | WaylandEvent::ToplevelRequest { .. }
            | WaylandEvent::ClientConnected { .. }
            | WaylandEvent::ClientError { .. }
            | WaylandEvent::PointerConstraint { .. } => {}
        }
    }

    /// Size limits from `xdg_toplevel.set_min_size`/`set_max_size` (0: none).
    fn set_limits(&mut self, min_size: (u32, u32), max_size: (u32, u32)) {
        let defaults = SizeConstraints::default();
        let mut c = self.meta.constraints;
        c.min_width = if min_size.0 > 0 {
            min_size.0 as f32
        } else {
            defaults.min_width
        };
        c.min_height = if min_size.1 > 0 {
            min_size.1 as f32
        } else {
            defaults.min_height
        };
        c.max_width = (max_size.0 > 0).then_some(max_size.0 as f32);
        c.max_height = (max_size.1 > 0).then_some(max_size.1 as f32);
        if c != self.meta.constraints {
            self.meta.constraints = c;
            self.lifecycle.mark_constraints_dirty();
        }
    }

    /// The toplevel's or a popup's window geometry within its buffer.
    fn window_geometry(&mut self, surface: SurfaceKey, x: i32, y: i32, width: u32, height: u32) {
        if surface == self.key {
            self.window_geometry = Some((x, y, width, height));
            self.geo_origin = (f64::from(x.max(0)), f64::from(y.max(0)));
        } else if let Some((_, p)) = self.popups.iter_mut().find(|(k, _)| *k == surface) {
            p.geometry = Some((x, y, width, height));
        }
    }

    fn send_configure(&mut self, configure: &WindowConfigure) {
        let (width, height) = super::super::pixels::configure_px(configure);
        self.outbox.push(WaylandCommand::ConfigureToplevel {
            surface: self.key,
            width,
            height,
            activated: self.focused || configure.flags.focused,
            maximized: configure.flags.maximized,
            fullscreen: configure.flags.fullscreen,
            resizing: configure.flags.resizing,
        });
    }

    /// Re-emit the last compositor configure (per `xdg-shell`, client state requests such as
    /// `set_maximized` or `set_fullscreen` always expect a configure reply even on no-op).
    pub fn resend_last_configure(&mut self) {
        if self.lifecycle.is_closed() {
            return;
        }
        if let Some(cfg) = self.last_configure {
            self.send_configure(&cfg);
        }
    }
}

impl SurfaceProvider for WaylandSurfaceProvider {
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
                self.last_configure = Some(configure);
                self.send_configure(&configure);
            }
            CompositorMessage::Focus { focused, .. } => {
                if focused == self.focused {
                    return;
                }
                self.focused = focused;
                if focused {
                    let surface = self
                        .popups
                        .iter()
                        .rev()
                        .find(|(_, p)| p.grab)
                        .map_or(self.key, |(k, _)| *k);
                    self.kb_target = Some(surface);
                    self.outbox.push(WaylandCommand::KeyboardFocus {
                        surface: Some(surface),
                    });
                } else {
                    self.keyboard_left();
                }
                if let Some(mut configure) = self.last_configure {
                    configure.flags.focused = focused;
                    self.send_configure(&configure);
                }
            }
            CompositorMessage::Visibility { .. } => {}
            CompositorMessage::Input { event, .. } => self.handle_input(event),
            CompositorMessage::CloseRequested { .. } => {
                if self.focused {
                    self.focused = false;
                    self.keyboard_left();
                } else {
                    self.dismiss_grab();
                }
                self.outbox
                    .push(WaylandCommand::CloseToplevel { surface: self.key });
                self.lifecycle.mark_closed_by_compositor();
                self.release_all();
            }
        }
    }

    /// With a crop or a scale (HiDPI buffer, `wp_viewport`), `expect_px` counts texels at the
    /// texture's scale: the configured logical size times texels per logical px, or the crop's
    /// own size before any configure.
    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        let mut desc = self.pixels.external_texture()?;
        let Some(v) = self.shown_view() else {
            return Some(desc);
        };
        if v.src.is_none() && v.scale == (1.0, 1.0) {
            return Some(desc);
        }
        let c = self.pixels.expect_px();
        let (cw, ch) = if c.0 > 0 && c.1 > 0 {
            (f64::from(c.0), f64::from(c.1))
        } else {
            let src = v
                .src
                .map_or((f64::from(desc.width), f64::from(desc.height)), |r| {
                    (f64::from(r[2]), f64::from(r[3]))
                });
            (src.0 / v.scale.0, src.1 / v.scale.1)
        };
        let px = |l: f64, k: f64| (l * k).round().clamp(1.0, f64::from(u32::MAX)) as u32;
        desc.expect_px = (px(cw, v.scale.0), px(ch, v.scale.1));
        Some(desc)
    }

    fn texture_src_rect(&self) -> Option<[f32; 4]> {
        self.pixels.external_texture()?;
        self.shown_view()?.src
    }

    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        let frame = self.pixels.take_frame()?;
        self.shm_in_flight_meta = self.shm_pending_meta.take();
        Some(frame)
    }

    fn take_gpu_surface(&mut self) -> Option<GpuSurfaceHandle> {
        let (handle, token) = self.gpu_pending.take()?;
        self.gpu_in_flight_meta = self.gpu_pending_meta.take();
        if let Some(prev) = self.gpu_in_flight.replace(token) {
            // Taken before but never reported presented: it was never sampled on screen.
            self.buffer_done_immediate(self.key, prev);
        }
        Some(handle)
    }
}
