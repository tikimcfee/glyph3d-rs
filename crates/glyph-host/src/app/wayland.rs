//! Nested Wayland apps and FrameRing producers: their events, launched apps, popups and
//! buffer release.

use super::*;

/// Format a concise single-entry diagnostic detail string for an unexpected [`ExitedApp`].
pub(super) fn format_exited_app_detail(app: &ExitedApp) -> String {
    let mut parts = vec![app.failure_notice()];
    parts.push(format!("pid={}", app.pid));
    parts.push(format!("elapsed={}ms", app.elapsed_ms));
    if let Some(ref path) = app.log_path {
        parts.push(format!("log={}", path.display()));
    }
    if let Some(tail) = app
        .stderr_tail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let last_line = tail
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(tail);
        let clipped: String = last_line.chars().take(160).collect();
        parts.push(format!("stderr={clipped}"));
    }
    parts.join(" | ")
}

/// Project a pane content-local rectangle `[x, y, width, height]` (top-left origin, +Y down,
/// below `titlebar_h`) through `pose` and `view_proj` into OS-window logical coordinates
/// `[x, y, width, height]`. Returns `None` if any corner lies behind the camera.
pub(super) fn project_pane_rect_to_screen(
    pose: glyph_wm::Transform3D,
    view_proj: glam::Mat4,
    viewport: (f32, f32),
    titlebar_h: f32,
    rect: [f32; 4],
) -> Option<[f32; 4]> {
    let [x, y, w, h] = rect;
    if !rect.iter().all(|v| v.is_finite()) || w < 0.0 || h < 0.0 {
        return None;
    }
    let y0 = y + titlebar_h;
    let project_pt = |lx: f32, ly: f32| -> Option<Vec2> {
        let world = pose.transform_point(glam::Vec3::new(lx, -ly, 0.0));
        let clip = view_proj * world.extend(1.0);
        if clip.w <= 1e-6 {
            return None;
        }
        let ndc = clip.truncate() / clip.w;
        Some(Vec2::new(
            (ndc.x * 0.5 + 0.5) * viewport.0,
            (0.5 - ndc.y * 0.5) * viewport.1,
        ))
    };
    let corners = [
        project_pt(x, y0)?,
        project_pt(x + w, y0)?,
        project_pt(x, y0 + h)?,
        project_pt(x + w, y0 + h)?,
    ];
    let min = corners.iter().fold(Vec2::INFINITY, |a, c| a.min(*c));
    let max = corners.iter().fold(Vec2::NEG_INFINITY, |a, c| a.max(*c));
    let vw = viewport.0.max(1.0);
    let vh = viewport.1.max(1.0);
    let sx = min.x.clamp(0.0, vw);
    let sy = min.y.clamp(0.0, vh);
    let sw = (max.x - min.x).max(1.0).min(vw);
    let sh = (max.y - min.y).max(1.0).min(vh);
    Some([sx, sy, sw, sh])
}

impl StageApp {
    pub(super) fn launch_wayland_app(&mut self, argv: &[String]) -> Result<TrackedAppInfo, String> {
        if let Some(display) = self.wayland.display().map(str::to_owned) {
            let runtime_dir = self.wayland.runtime_dir();
            return self.launcher.spawn_isolated_wayland_app(
                argv,
                &display,
                runtime_dir.as_deref(),
            );
        }
        #[cfg(target_os = "macos")]
        {
            // Note: on macOS, `spawn_native_app` falls back to `open -n -a`, which hands the
            // bundle off to LaunchServices and exits immediately, so the launched GUI app is
            // not tracked or killable through `AppLauncher`'s process registry.
            self.launcher.spawn_native_app(argv)
        }
        #[cfg(not(target_os = "macos"))]
        Err("nested Wayland compositor is not running".to_owned())
    }

    pub(super) fn reap_tracked_apps(&mut self) {
        let exited = self.launcher.reap();
        if exited.is_empty() {
            return;
        }
        for app in &exited {
            self.on_tracked_app_exited(app);
        }
        if self.palette.is_open() {
            self.hydrate_palette_dynamic();
        }
    }

    pub(super) fn on_tracked_app_exited(&mut self, app: &ExitedApp) {
        // `AppLauncher::reap` already logged the full exit details (exit code, stderr tail,
        // log path) via `tracing`. Surface unexpected exits into Stage's diagnostics ring buffer
        // and transient HUD notice pill (requesting an immediate redraw).
        if app.is_unexpected_failure() {
            let detail = format_exited_app_detail(app);
            tracing::debug!(
                pid = app.pid,
                notice = %app.failure_notice(),
                "glyph-host: unexpected app exit observed"
            );
            self.record_diagnostic_error("app", app.failure_notice(), detail);
        } else {
            self.diagnostics.record(
                "info",
                "app",
                format!(
                    "app '{}' (pid {}) exited cleanly after {} ms",
                    app.name, app.pid, app.elapsed_ms
                ),
            );
        }
    }

    pub(super) fn handle_wayland_toplevel_request(
        &mut self,
        sid: SurfaceId,
        action: glyph_wayland::ToplevelAction,
    ) {
        let Some(&win_id) = self.wm.surface_window.get(&sid) else {
            return;
        };
        match action {
            glyph_wayland::ToplevelAction::Fullscreen(want) => {
                let prev_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
                self.wm.set_window_fullscreen(win_id, want);
                self.mark_state_dirty();
                let new_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
                if new_cfg == prev_cfg {
                    if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                        w.resend_last_configure();
                    }
                }
            }
            glyph_wayland::ToplevelAction::Maximize(want) => {
                let prev_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
                self.wm.set_window_maximized(win_id, want);
                self.mark_state_dirty();
                let new_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
                if new_cfg == prev_cfg {
                    if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                        w.resend_last_configure();
                    }
                }
            }
            glyph_wayland::ToplevelAction::Move => {
                if !self.left_mouse_down || self.drag.is_active() {
                    return;
                }
                if !matches!(
                    self.pointer_router.hovered(),
                    Some(HoverOwner::WindowSurface(hover_win, hover_sid))
                        if hover_win == win_id && hover_sid == sid
                ) {
                    return;
                }
                let Some(output_id) = self.pointer_output else {
                    return;
                };
                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let winit_id = screen.window.id();
                let Some(screen_px) = self.cursor_pos.get(&winit_id).copied() else {
                    return;
                };
                let viewport = screen.logical_size;
                let camera = screen.camera;
                let ev = self
                    .drag
                    .begin_client_move(output_id, win_id, screen_px, viewport, &camera, &self.wm);
                if ev.consumed {
                    self.dismiss_grabbing_popups_except(None);
                    if let Some(leave) = self.pointer_router.clear_hover() {
                        self.route_surface_events(vec![leave]);
                    }
                    for wm_action in ev.actions {
                        self.dispatch_wm_action(wm_action);
                    }
                    self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                }
            }
            glyph_wayland::ToplevelAction::Resize { edges } => {
                if !self.left_mouse_down || self.drag.is_active() {
                    return;
                }
                if !matches!(
                    self.pointer_router.hovered(),
                    Some(HoverOwner::WindowSurface(hover_win, hover_sid))
                        if hover_win == win_id && hover_sid == sid
                ) {
                    return;
                }
                let Some(output_id) = self.pointer_output else {
                    return;
                };
                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let winit_id = screen.window.id();
                let Some(screen_px) = self.cursor_pos.get(&winit_id).copied() else {
                    return;
                };
                let ev = self
                    .drag
                    .begin_client_resize(output_id, win_id, edges, screen_px, &self.wm);
                if ev.consumed {
                    self.dismiss_grabbing_popups_except(None);
                    if let Some(leave) = self.pointer_router.clear_hover() {
                        self.route_surface_events(vec![leave]);
                    }
                    for wm_action in ev.actions {
                        self.dispatch_wm_action(wm_action);
                    }
                    self.drain_wm_effects();
                    self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                }
            }
            glyph_wayland::ToplevelAction::Minimize => {
                log::debug!(
                    "glyph-host: ignoring minimize request for window {:?} in spatial strip WM",
                    win_id
                );
            }
            glyph_wayland::ToplevelAction::WindowMenu { .. } => {}
        }
    }

    /// Handle a `SurfacePort` producer's fullscreen request (`SetFullscreen { fullscreen }`).
    /// Entering fullscreen is gated on keyboard focus so background tabs cannot steal fullscreen;
    /// exiting fullscreen is always honored. Always resends the last `Configure` when the request
    /// produces no WM configure change so the producer is never left waiting.
    pub(super) fn handle_surface_fullscreen_request(&mut self, sid: SurfaceId, want: bool) {
        let Some(&win_id) = self.wm.surface_window.get(&sid) else {
            return;
        };
        let allowed = !want || self.wm.seat.keyboard_focus == Some(win_id);
        let prev_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
        if allowed {
            self.wm.set_window_fullscreen(win_id, want);
            self.mark_state_dirty();
        }
        let new_cfg = self.wm.windows.get(&win_id).and_then(|w| w.configured);
        if !allowed || new_cfg == prev_cfg {
            if let Some(HostProvider::ExternalRing(r)) = self.providers.get_mut(&sid) {
                r.resend_last_configure();
            }
        }
    }

    /// Project the focused pane's reported IME caret rectangle into OS-window logical coordinates
    /// and forward it to `winit::window::Window::set_ime_cursor_area`. Returns the projected
    /// `[x, y, width, height]` when `sid` is focused, shown, and has a valid IME area.
    pub(super) fn apply_focused_ime_area(&self, sid: SurfaceId) -> Option<[f32; 4]> {
        let win_id = self.wm.seat.keyboard_focus?;
        let win = self.wm.windows.get(&win_id)?;
        if win.surface != sid {
            return None;
        }
        let rect = match self.providers.get(&sid)? {
            HostProvider::ExternalRing(r) => r.ime_area()?,
            _ => return None,
        };
        let out_id = self.shown_output_of_surface(sid)?;
        let (viewport, camera) = self.output_view(out_id)?;
        let titlebar_h = if win.flags.fullscreen {
            0.0
        } else {
            self.live_config.theme.titlebar_height
        };
        let pose = self.animator.visual_window(win).transform;
        let screen_rect = project_pane_rect_to_screen(
            pose,
            camera.view_proj(viewport),
            viewport,
            titlebar_h,
            rect,
        )?;
        if let Some(screen) = self.screens.get(out_id) {
            screen.window.set_ime_cursor_area(
                winit::dpi::LogicalPosition::new(
                    f64::from(screen_rect[0]),
                    f64::from(screen_rect[1]),
                ),
                winit::dpi::LogicalSize::new(f64::from(screen_rect[2]), f64::from(screen_rect[3])),
            );
        }
        Some(screen_rect)
    }

    /// Route nested Wayland server events: new toplevels open windows, the rest reach their
    /// provider.
    #[cfg(test)]
    pub(super) fn drain_wayland_events(&mut self) -> bool {
        self.drain_wayland_events_with_event_loop(None)
    }

    pub(super) fn drain_wayland_events_with_event_loop(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
    ) -> bool {
        let events = self.wayland.drain_events();
        if events.is_empty() {
            return false;
        }
        for ev in events {
            match self.wayland.route(ev) {
                WaylandRoute::New { key, title, app_id } => {
                    tracing::info!(
                        client = key.client.0,
                        surface = key.object_id,
                        title = %title,
                        app_id = %app_id,
                        "glyph-host: wayland toplevel opened"
                    );
                    let sid = self.alloc_surface_id();
                    let tex_id = self.alloc_texture_id();
                    let provider = WaylandSurfaceProvider::new(
                        sid,
                        key,
                        tex_id,
                        title,
                        app_id,
                        self.wayland.epoch(),
                    );
                    if self
                        .register_provider_window(HostProvider::Wayland(Box::new(provider)), None)
                        .is_some()
                    {
                        self.wayland.bind(key, sid);
                    } else {
                        tracing::warn!(
                            client = key.client.0,
                            surface = key.object_id,
                            "glyph-host: no workspace for wayland toplevel"
                        );
                        self.wayland
                            .send(glyph_wayland::WaylandCommand::CloseToplevel { surface: key });
                    }
                }
                WaylandRoute::Surface(sid, ev) => {
                    // Non-commit visual state changes (popups, subsurfaces, geometry, src_crop,
                    // map/unmap) mutate the provider directly without emitting a toplevel
                    // `SurfaceMessage::Commit`, so mark `sid`'s owning output if shown.
                    let visual_non_commit = matches!(
                        ev,
                        glyph_wayland::WaylandEvent::WindowGeometry { .. }
                            | glyph_wayland::WaylandEvent::SurfaceState { .. }
                            | glyph_wayland::WaylandEvent::PopupNew { .. }
                            | glyph_wayland::WaylandEvent::PopupMoved { .. }
                            | glyph_wayland::WaylandEvent::PopupClosed { .. }
                            | glyph_wayland::WaylandEvent::SubsurfaceTree { .. }
                            | glyph_wayland::WaylandEvent::Mapped { .. }
                            | glyph_wayland::WaylandEvent::Unmapped { .. }
                    );
                    if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                        w.handle_wayland_event(ev);
                    }
                    if visual_non_commit {
                        self.mark_surface_output_if_shown(sid);
                    }
                }
                WaylandRoute::Closed(sids) => {
                    for sid in sids {
                        if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                            w.mark_closed();
                        }
                    }
                }
                WaylandRoute::SelectionChanged(text) => {
                    if let Some(cb) = self.clipboard.as_mut() {
                        cb.on_guest_selection(text.clone());
                    }
                    self.sync_clipboard_to_focused_remote(&text, None);
                }
                WaylandRoute::CursorShape(client, shape) => {
                    let cursor = glyph_port::PaneCursor::Shape {
                        shape: glyph_port::CursorShape::from_wayland_shape(shape),
                    };
                    self.wayland_cursors.insert(client, cursor);
                    self.refresh_hovered_wayland_client_cursor(event_loop, client);
                }
                WaylandRoute::CursorSurface {
                    client,
                    hotspot,
                    frame,
                } => {
                    let cursor = match frame.and_then(|f| {
                        glyph_port::CursorImage::from_wayland_shm(
                            f.width,
                            f.height,
                            f.stride,
                            f.format == glyph_wayland::ShmFormat::Xrgb8888,
                            &f.data,
                            hotspot,
                            f.logical_size,
                            glyph_port::MAX_CURSOR_DIM,
                        )
                    }) {
                        Some(img) => glyph_port::PaneCursor::Image(img),
                        None => glyph_port::PaneCursor::Hidden,
                    };
                    self.wayland_cursors.insert(client, cursor);
                    self.refresh_hovered_wayland_client_cursor(event_loop, client);
                }
                WaylandRoute::ToplevelRequest(sid, action) => {
                    self.handle_wayland_toplevel_request(sid, action);
                }
                WaylandRoute::ClientConnected { client, pid } => {
                    tracing::info!(
                        client = client.0,
                        pid = ?pid,
                        "glyph-host: wayland client connected"
                    );
                    self.diagnostics.record(
                        "info",
                        "wayland",
                        format!("wayland client {} connected (pid {:?})", client.0, pid),
                    );
                }
                WaylandRoute::ClientError {
                    client,
                    pid,
                    reason,
                } => {
                    tracing::warn!(
                        client = client.0,
                        pid = ?pid,
                        reason = %reason,
                        "glyph-host: wayland client protocol error"
                    );
                    self.record_diagnostic_error(
                        "wayland",
                        format!("WL ERR: client {}", client.0),
                        format!(
                            "wayland client {} (pid {:?}) protocol error: {reason}",
                            client.0, pid
                        ),
                    );
                }
                WaylandRoute::Ignore => {}
            }
        }
        for client in self.wayland.take_disconnected_clients() {
            self.wayland_cursors.remove(&client);
        }
        true
    }

    /// Route SurfacePort producer events: connections open windows, frames reach providers.
    #[cfg(test)]
    pub(super) fn drain_frame_ring_events(&mut self) -> bool {
        self.drain_frame_ring_events_with_event_loop(None)
    }

    pub(super) fn drain_frame_ring_events_with_event_loop(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
    ) -> bool {
        let events = match self.frame_ring.as_ref() {
            Some(ring) => ring.drain_events(),
            None => return false,
        };
        if events.is_empty() {
            return false;
        }
        for ev in events {
            let Some(route) = self.frame_ring.as_mut().map(|r| r.route(ev)) else {
                break;
            };
            match route {
                RingRoute::New {
                    port,
                    meta,
                    client_clipboard_chords,
                } => {
                    let sid = self.alloc_surface_id();
                    let tex_id = self.alloc_texture_id();
                    let initial_scale = self
                        .wm
                        .seat
                        .active_output
                        .and_then(|out_id| {
                            self.screens
                                .get(out_id)
                                .map(|s| s.scale_factor)
                                .or_else(|| self.wm.outputs.get(&out_id).map(|o| o.scale_factor))
                        })
                        .unwrap_or(1.0);
                    let provider = ExternalRingProvider::new(sid, port, tex_id, meta)
                        .with_initial_scale(initial_scale)
                        .with_client_clipboard_chords(client_clipboard_chords);
                    if self
                        .register_provider_window(
                            HostProvider::ExternalRing(Box::new(provider)),
                            None,
                        )
                        .is_some()
                    {
                        if let Some(ring) = self.frame_ring.as_mut() {
                            ring.bind_surface(port, sid);
                        }
                    } else if let Some(ring) = self.frame_ring.as_ref() {
                        ring.send(port, glyph_port::SurfacePortResponse::CloseRequested);
                        ring.disconnect(port);
                    }
                }
                RingRoute::Surface(sid, ev) => {
                    let (cursor_dirty, pending_clip, ime_dirty, overlay_dirty) =
                        if let Some(HostProvider::ExternalRing(r)) = self.providers.get_mut(&sid) {
                            r.handle_ring_event(ev);
                            (
                                r.take_cursor_dirty(),
                                r.take_pending_clipboard(),
                                r.take_ime_area_dirty(),
                                r.take_overlay_visual_dirty(),
                            )
                        } else {
                            (false, None, false, false)
                        };
                    if cursor_dirty {
                        self.refresh_hovered_pane_cursor(event_loop, sid);
                    }
                    if let Some((text, primary)) = pending_clip {
                        let _ = self.apply_pane_clipboard_write(sid, text, primary);
                    }
                    if ime_dirty {
                        let _ = self.apply_focused_ime_area(sid);
                    }
                    if overlay_dirty {
                        self.mark_surface_output_if_shown(sid);
                    }
                }
                RingRoute::FullscreenRequest(sid, want) => {
                    self.handle_surface_fullscreen_request(sid, want);
                }
                RingRoute::Closed(sid) => {
                    if let Some(HostProvider::ExternalRing(r)) = self.providers.get_mut(&sid) {
                        r.mark_closed();
                    }
                }
                RingRoute::Ignore => {}
            }
        }
        true
    }

    pub(super) fn flush_provider_outboxes(&mut self) {
        let ring = self.frame_ring.as_ref();
        for provider in self.providers.values_mut() {
            provider.flush_outbox(&self.wayland, ring);
        }
    }

    pub(super) fn forget_port_surface(&mut self, sid: SurfaceId) {
        self.wayland.forget(sid);
        if let Some(ring) = self.frame_ring.as_mut() {
            ring.forget(sid);
        }
    }

    pub(super) fn collect_retired_buffers(&mut self) {
        for provider in self.providers.values_mut() {
            self.gpu_retirer.extend(provider.take_retired_gpu_tokens());
        }
    }

    fn emit_retired_gpu_releases(&self, releases: crate::media::RetiredGpuReleases) {
        for (surface, buffer_id, commit_id) in releases.wayland {
            self.wayland
                .send(glyph_wayland::WaylandCommand::BufferDone {
                    surface,
                    buffer_id,
                    commit_id,
                });
        }
        if let Some(ring) = self.frame_ring.as_ref() {
            for (port, iosurface_id, serial) in releases.surface_port {
                ring.send(
                    port,
                    glyph_port::SurfacePortResponse::GpuFrameReleased {
                        iosurface_id,
                        serial,
                    },
                );
            }
        }
    }

    /// Attach all retired GPU tokens (Wayland DMA-BUFs, SurfacePort `IOSurface`s, and hardware
    /// media `SurfaceLease` pools) to `gpu.queue.on_submitted_work_done` so producers never
    /// recycle a surface while a previously submitted GPU render pass is still sampling it.
    pub(super) fn schedule_pending_gpu_releases(&mut self) {
        let wake = self.make_wake_fn();
        let immediate = self.gpu_retirer.schedule(self.gpu.as_ref(), wake);
        self.emit_retired_gpu_releases(immediate);
    }

    #[cfg(test)]
    pub(super) fn schedule_pending_gpu_releases_with(&mut self, gpu: &GpuContext) {
        let wake = self.make_wake_fn();
        let immediate = self.gpu_retirer.schedule(Some(gpu), wake);
        self.emit_retired_gpu_releases(immediate);
    }

    /// Poll completed GPU submissions, dropping finished `SurfaceLease` tokens (returning pool
    /// slots) and emitting deferred `WaylandCommand::BufferDone` and
    /// `SurfacePortResponse::GpuFrameReleased` notifications.
    pub(super) fn flush_completed_gpu_releases(&mut self) -> bool {
        self.flush_completed_gpu_releases_inner(None)
    }

    pub(super) fn flush_completed_gpu_releases_inner(
        &mut self,
        override_gpu: Option<&GpuContext>,
    ) -> bool {
        let gpu = override_gpu.or(self.gpu.as_ref());
        let (flushed, ready) = self.gpu_retirer.flush(gpu);
        self.emit_retired_gpu_releases(ready);
        flushed
    }

    #[cfg(test)]
    pub(super) fn flush_completed_gpu_releases_with(&mut self, gpu: &GpuContext) -> bool {
        let (flushed, ready) = self.gpu_retirer.flush(Some(gpu));
        self.emit_retired_gpu_releases(ready);
        flushed
    }

    pub(super) fn active_popup_hit_regions(&self, output_id: OutputId) -> Vec<PopupHitRegion> {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let ws_ids: Vec<WorkspaceId> =
            if out.overview || self.wm.projection == CameraProjection::Perspective {
                out.workspaces.clone()
            } else {
                vec![out.active_workspace]
            };
        let mut out_regions = Vec::new();
        for ws_id in ws_ids {
            let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                continue;
            };
            for win_id in ws
                .layout
                .windows()
                .into_iter()
                .chain(ws.floating.iter().copied())
            {
                let Some(win) = self.wm.windows.get(&win_id) else {
                    continue;
                };
                if !win.visible {
                    continue;
                }
                if let Some(provider) = self.providers.get(&win.surface) {
                    for content_rect in provider.popup_overlay_rects() {
                        out_regions.push(PopupHitRegion {
                            window: win.id,
                            surface: win.surface,
                            content_rect,
                        });
                    }
                }
            }
        }
        out_regions
    }

    pub(super) fn dismiss_grabbing_popups_except(&mut self, keep: Option<SurfaceId>) {
        let mut dismissed_any = false;
        for (&sid, provider) in &mut self.providers {
            if keep == Some(sid) {
                continue;
            }
            dismissed_any |= provider.dismiss_grab_popups();
        }
        if dismissed_any {
            self.flush_provider_outboxes();
        }
    }
}
