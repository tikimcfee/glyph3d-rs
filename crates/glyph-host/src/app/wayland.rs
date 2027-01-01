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

    /// Route nested Wayland server events: new toplevels open windows, the rest reach their
    /// provider.
    pub(super) fn drain_wayland_events(&mut self) -> bool {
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
                        cb.on_guest_selection(text);
                    }
                }
                WaylandRoute::CursorShape(client, shape) => {
                    let icon = wayland_cursor_shape_to_winit(shape);
                    self.wayland_cursors.insert(client, icon);
                    if !self.drag.is_active() {
                        let hovered_matches = matches!(
                            self.pointer_router.hovered(),
                            Some(HoverOwner::WindowSurface(_, sid))
                                if matches!(
                                    self.providers.get(&sid),
                                    Some(HostProvider::Wayland(w)) if w.client_id() == client
                                )
                        );
                        if hovered_matches {
                            if let Some(active_out) = self.wm.seat.active_output {
                                self.set_output_cursor(active_out, icon);
                            }
                        }
                    }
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
        true
    }

    /// Route SurfacePort producer events: connections open windows, frames reach providers.
    pub(super) fn drain_frame_ring_events(&mut self) -> bool {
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
                RingRoute::New { port, meta } => {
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
                        .with_initial_scale(initial_scale);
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
                    if let Some(HostProvider::ExternalRing(r)) = self.providers.get_mut(&sid) {
                        r.handle_ring_event(ev);
                    }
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
                if let Some(HostProvider::Wayland(w)) = self.providers.get(&win.surface) {
                    for content_rect in w.popup_overlay_rects() {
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
            if let HostProvider::Wayland(w) = provider {
                dismissed_any |= w.dismiss_grab_popups();
            }
        }
        if dismissed_any {
            self.flush_provider_outboxes();
        }
    }
}
