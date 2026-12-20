//! The per-frame tick: poll providers, apply WM effects, animate cameras, schedule the
//! next frame.

use super::*;

impl StageApp {
    pub(super) fn poll_providers(&mut self, dt_secs: f32) -> bool {
        let mut any_changed = false;
        let mut messages = Vec::new();
        for provider in self.providers.values_mut() {
            messages.extend(provider.as_provider_mut().poll(dt_secs));
        }

        let mut unregistered = Vec::new();
        let mut hovered_surface_committed = false;
        for msg in messages {
            match msg {
                SurfaceMessage::Register { .. } => {
                    any_changed = true;
                }
                SurfaceMessage::Commit {
                    surface,
                    ack_configure,
                    committed_size,
                    ..
                } => {
                    if self
                        .hovered_link
                        .as_ref()
                        .is_some_and(|h| h.surface_id == surface)
                    {
                        hovered_surface_committed = true;
                    }
                    if self
                        .wm
                        .commit_surface(surface, ack_configure, committed_size)
                    {
                        any_changed = true;
                    }
                }
                SurfaceMessage::UpdateMeta {
                    surface,
                    title,
                    urgent,
                    constraints,
                } => {
                    if let Some(&win_id) = self.wm.surface_window.get(&surface) {
                        if let Some(win) = self.wm.windows.get_mut(&win_id) {
                            if let Some(t) = title {
                                win.title = t;
                            }
                            if let Some(u) = urgent {
                                win.flags.urgent = u;
                            }
                            if let Some(c) = constraints {
                                win.constraints = c;
                            }
                            any_changed = true;
                        }
                    }
                }
                SurfaceMessage::RequestFocus { surface } => {
                    if let Some(&win_id) = self.wm.surface_window.get(&surface) {
                        self.wm.dispatch(WmAction::FocusWindow(win_id));
                        any_changed = true;
                    }
                }
                SurfaceMessage::Unregister { surface } => {
                    unregistered.push(surface);
                    any_changed = true;
                }
            }
        }

        for sid in unregistered {
            let win_id = self.wm.surface_window.get(&sid).copied();
            if let Some(win_id) = win_id {
                let kill_target = self.surface_kill_target(win_id, sid);
                let _ = self.kill_arm.cancel_target(&kill_target);
            }
            self.forget_port_surface(sid);
            if let Some(mut provider) = self.providers.remove(&sid) {
                if let HostProvider::Terminal(term) = &provider {
                    let zoom_key = terminals::term_zoom_key(term.target(), term.id());
                    if self.pane_font_sizes.remove(&zoom_key).is_some() {
                        self.mark_state_dirty();
                    }
                }
                provider.flush_outbox(&self.wayland, self.frame_ring.as_ref());
                self.pending_gpu_releases
                    .extend(provider.take_retired_buffers());
                if let Some(comp) = self.compositor.as_mut() {
                    provider.unregister_gpu(comp);
                }
            }
            if let Some(win_id) = win_id {
                self.wm.dispatch(WmAction::CloseWindow(win_id));
            }
        }
        self.schedule_pending_gpu_releases();
        if self.drain_terminal_side_effects() {
            any_changed = true;
        }
        if hovered_surface_committed {
            self.refresh_hovered_terminal_link_from_cursor();
        }

        any_changed
    }

    pub(super) fn drain_wm_effects(&mut self) {
        let effects = self.wm.drain_effects();
        for effect in effects {
            match effect {
                WmEffect::ConfigureWindow {
                    surface, configure, ..
                } => self.configure_window(surface, configure),
                WmEffect::CloseSurface { window, surface } => self.close_surface(window, surface),
                WmEffect::FocusChanged { previous, current } => {
                    self.focus_changed(previous, current)
                }
                WmEffect::WorkspaceChanged { output, workspace } => {
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::WorkspaceChanged { output, workspace });
                    }
                    self.screens.mark_redraw(output);
                }
                WmEffect::ProjectionChanged { output, projection } => {
                    self.projection_changed(output, projection)
                }
                WmEffect::OverviewChanged { output, overview } => {
                    self.overview_changed(output, overview)
                }
                WmEffect::WorkingAreaChanged { output, .. } => {
                    self.sync_camera_for_output(output);
                    self.screens.mark_redraw(output);
                }
                WmEffect::Damage { output } => {
                    self.screens.mark_redraw(output);
                }
            }
        }
    }

    fn configure_window(&mut self, surface: SurfaceId, mut configure: glyph_wm::WindowConfigure) {
        if !configure.flags.fullscreen {
            configure.height = (configure.height - self.live_config.theme.titlebar_height).max(1.0);
        }
        if let Some(provider) = self.providers.get_mut(&surface) {
            provider
                .as_provider_mut()
                .handle_message(CompositorMessage::Configure { surface, configure });
        }
    }

    fn close_surface(&mut self, window: WindowId, surface: SurfaceId) {
        if self
            .hovered_link
            .as_ref()
            .is_some_and(|h| h.window_id == window || h.surface_id == surface)
        {
            self.clear_hovered_terminal_link();
        }
        let kill_target = self.surface_kill_target(window, surface);
        let _ = self.kill_arm.cancel_target(&kill_target);
        self.pointer_router.clear_window(window);
        self.drag.clear_window(window);
        self.animator.forget(window);
        self.window_titlebars.remove(&window);
        self.titlebar_cache.remove(&window);
        self.mark_state_dirty();
        self.forget_port_surface(surface);
        if let Some(mut provider) = self.providers.remove(&surface) {
            provider
                .as_provider_mut()
                .handle_message(CompositorMessage::CloseRequested { surface });
            // Deliver the close (and anything queued before it) before dropping.
            provider.flush_outbox(&self.wayland, self.frame_ring.as_ref());
            self.pending_gpu_releases
                .extend(provider.take_retired_buffers());
            if let Some(comp) = self.compositor.as_mut() {
                provider.unregister_gpu(comp);
                comp.forget_window(window);
            }
            self.schedule_pending_gpu_releases();
        } else if let Some(comp) = self.compositor.as_mut() {
            comp.forget_window(window);
        }
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::WindowClosed { window });
        }
        self.screens.mark_redraw_all();
    }

    fn focus_changed(&mut self, previous: Option<WindowId>, current: Option<WindowId>) {
        if previous != current {
            if let Some(prev) = previous {
                let prev_target = self.window_kill_target(prev);
                let _ = self.kill_arm.cancel_target(&prev_target);
            }
        }
        let _ = self.kill_arm.cancel_if_focus_changed(current);
        // A window opened in the background is seen once it has focus.
        if let Some(win) = current.and_then(|w| self.wm.windows.get(&w)) {
            self.terms.unseen.remove(&win.surface);
        }
        let ring = self.frame_ring.as_ref();
        if let Some(prev_win) = previous {
            if let Some(prev_sid) = self.wm.windows.get(&prev_win).map(|w| w.surface) {
                if let Some(p) = self.providers.get_mut(&prev_sid) {
                    p.as_provider_mut()
                        .handle_message(CompositorMessage::Focus {
                            surface: prev_sid,
                            focused: false,
                        });
                    // Flush leave before enter so focus handoff is strictly ordered.
                    p.flush_outbox(&self.wayland, ring);
                }
            }
        }
        if let Some(cur_win) = current {
            if let Some(cur_sid) = self.wm.windows.get(&cur_win).map(|w| w.surface) {
                if let Some(p) = self.providers.get_mut(&cur_sid) {
                    p.as_provider_mut()
                        .handle_message(CompositorMessage::Focus {
                            surface: cur_sid,
                            focused: true,
                        });
                    p.flush_outbox(&self.wayland, ring);
                }
            }
        }
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::FocusChanged { window: current });
        }
        self.screens.mark_redraw_all();
    }

    fn projection_changed(&mut self, output: OutputId, projection: CameraProjection) {
        let output_ids = self.screens.output_ids();
        match projection {
            CameraProjection::Perspective => {
                for out_id in &output_ids {
                    if !self.user_orbited_3d(*out_id) {
                        if let Some(screen) = self.screens.get_mut(*out_id) {
                            if screen.camera.projection == CameraProjection::Ortho {
                                // Seed a straight-on perspective pose that matches
                                // the current ortho view 1:1 so `step_camera` swoops
                                // smoothly into the angled 3D landing view.
                                let vis_h = screen.logical_size.1 / screen.camera.zoom.max(0.08);
                                screen.camera.projection = CameraProjection::Perspective;
                                screen.camera.yaw = 0.0;
                                screen.camera.pitch = 0.0;
                                screen.camera.zoom = 1.0;
                                screen.camera.distance = perspective_ortho_equivalent_distance(
                                    vis_h,
                                    screen.camera.fov_y,
                                );
                            }
                        }
                    }
                    self.sync_camera_for_output(*out_id);
                    self.screens.mark_redraw(*out_id);
                }
            }
            CameraProjection::Ortho => {
                self.clear_user_orbits();
                for out_id in &output_ids {
                    self.sync_camera_for_output(*out_id);
                    self.screens.mark_redraw(*out_id);
                }
            }
        }
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::ProjectionChanged { output, projection });
        }
    }

    fn overview_changed(&mut self, output: OutputId, overview: bool) {
        self.sync_camera_for_output(output);
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::OverviewChanged { output, overview });
        }
        self.screens.mark_redraw(output);
    }

    /// Recompute `out_id`'s framed `target_camera` and snap immediately when animations are off.
    pub(super) fn sync_camera_for_output(&mut self, out_id: OutputId) {
        self.sync_output_camera_target(out_id);
        if !self.live_config.anim.enabled {
            if let Some(screen) = self.screens.get_mut(out_id) {
                screen.snap_camera();
            }
        }
    }

    /// Recompute framed `target_camera` across all outputs (snapping when animations are off).
    pub(super) fn sync_cameras_all(&mut self) {
        let output_ids = self.screens.output_ids();
        for out_id in output_ids {
            self.sync_camera_for_output(out_id);
        }
    }

    /// Recompute `out_id`'s framed `target_camera` and snap unconditionally (boot / restore / new
    /// output).
    pub(super) fn sync_and_snap_camera(&mut self, out_id: OutputId) {
        self.sync_output_camera_target(out_id);
        if let Some(screen) = self.screens.get_mut(out_id) {
            screen.snap_camera();
        }
    }

    /// Compute and apply the framed `target_camera` for `out_id` based on current projection,
    /// overview / Fit-All state, dock exclusive zone (`working_area`), and live `ComposeConfig`.
    pub(super) fn sync_output_camera_target(&mut self, out_id: OutputId) {
        let Some(out) = self.wm.outputs.get(&out_id) else {
            return;
        };
        if self.wm.active_output_anchor(out_id).is_none() {
            return;
        }
        let overview = out.overview;
        let overview_fit_all = out.overview_fit_all;
        let proj = self.wm.projection;
        let wa = self.wm.working_area(out_id);
        let compose_cfg = self.live_config.compose.clone();
        let user_orbited = self.user_orbited_3d(out_id);

        let Some(screen_ref) = self.screens.get(out_id) else {
            return;
        };
        let logical_size = screen_ref.logical_size;
        let fov_y = screen_ref.target_camera.fov_y;
        let cur_yaw = screen_ref.target_camera.yaw;
        let cur_pitch = screen_ref.target_camera.pitch;
        let cur_distance = screen_ref.target_camera.distance;

        match proj {
            CameraProjection::Ortho => {
                let (target, zoom) = if overview && overview_fit_all {
                    compute_fit_all_ortho(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        compose_cfg.fit_all_min_zoom,
                    )
                } else {
                    compute_ortho_camera(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        overview,
                        compose_cfg.overview_zoom,
                    )
                };
                if let Some(screen) = self.screens.get_mut(out_id) {
                    screen.target_camera.projection = CameraProjection::Ortho;
                    screen.target_camera.target = target;
                    screen.target_camera.zoom = zoom;
                }
            }
            CameraProjection::Perspective => {
                if overview && overview_fit_all {
                    let (yaw, pitch) = if user_orbited {
                        (cur_yaw, cur_pitch)
                    } else {
                        (
                            compose_cfg.perspective_yaw_deg.to_radians(),
                            compose_cfg.perspective_pitch_deg.to_radians(),
                        )
                    };
                    let (target, distance) = compute_fit_all_perspective(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        yaw,
                        pitch,
                        fov_y,
                        compose_cfg.fit_all_min_zoom,
                    );
                    if let Some(screen) = self.screens.get_mut(out_id) {
                        screen.target_camera.projection = CameraProjection::Perspective;
                        screen.target_camera.zoom = 1.0;
                        screen.target_camera.yaw = yaw;
                        screen.target_camera.pitch = pitch;
                        screen.target_camera.distance = distance;
                        screen.target_camera.target = target;
                    }
                } else if user_orbited {
                    let target = compute_perspective_target(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        cur_yaw,
                        cur_pitch,
                        cur_distance,
                        fov_y,
                    );
                    if let Some(screen) = self.screens.get_mut(out_id) {
                        screen.target_camera.projection = CameraProjection::Perspective;
                        screen.target_camera.zoom = 1.0;
                        screen.target_camera.target = target;
                    }
                } else {
                    let landing = compute_perspective_landing(
                        &self.wm,
                        out_id,
                        logical_size,
                        wa,
                        &compose_cfg,
                        fov_y,
                    );
                    if let Some(screen) = self.screens.get_mut(out_id) {
                        let near = screen.target_camera.near;
                        let far = screen.target_camera.far;
                        screen.target_camera = landing;
                        screen.target_camera.near = near;
                        screen.target_camera.far = far;
                    }
                }
            }
        }
    }

    pub(super) fn step_animations(&mut self, dt_secs: f32) -> bool {
        let anim_enabled = self.live_config.anim.enabled;
        let dt = dt_secs.clamp(0.0, 0.1);
        let mut animating = if anim_enabled {
            // `WmState::tick` is the single owner of workspace `view_offset` easing and re-placement.
            let wm_moved = self.wm.tick(dt);
            if wm_moved {
                self.drain_wm_effects();
            }
            let mut step_anim = wm_moved
                | self
                    .animator
                    .sync_and_step(&self.wm, dt, self.drag.active_window());
            if let Some(ws_id) = self.drag.direct_snap_workspace().or_else(|| {
                self.dock
                    .is_resizing()
                    .then(|| self.wm.active_workspace())
                    .flatten()
            }) {
                step_anim |= self.animator.snap_workspace(&self.wm, ws_id);
            }
            step_anim
        } else {
            if self.wm.snap_views() {
                self.drain_wm_effects();
            }
            self.animator.snap_all(&self.wm);
            false
        };

        // Sync each output's target camera to the active workspace's framing (Ortho 1:1, standard
        // overview, Fit-All / Fit-Most overview, or angled 3D Perspective landing). While actively
        // dragging the dock resize edge in Overview or 3D Perspective, snap the camera 1:1 so the
        // scene slides immediately with the pointer with zero rubber-band lag (`Super+B` toggle
        // glides smoothly via `step_camera`).
        let dock_resizing = self.dock.is_resizing();
        let output_ids = self.screens.output_ids();
        for out_id in output_ids {
            self.sync_output_camera_target(out_id);
            let snap_for_dock_drag = dock_resizing
                && (self.wm.projection == CameraProjection::Perspective
                    || self.wm.outputs.get(&out_id).is_some_and(|o| o.overview));
            if let Some(screen) = self.screens.get_mut(out_id) {
                if anim_enabled && !snap_for_dock_drag {
                    if screen.step_camera(dt) {
                        animating = true;
                    }
                } else {
                    screen.snap_camera();
                }
            }
        }

        // Smoothly fade in the empty-viewport content-boundary cue (`0.0 -> 1.0`) whenever an
        // output lands on an empty viewport outside Overview / Live World; settle cleanly so an
        // idle Stage stays at 0 Hz.
        const EMPTY_CUE_FADE_RATE: f32 = 10.0;
        const EMPTY_CUE_SNAP: f32 = 0.005;
        let world_active = self.world_field.is_active();
        let tracked_outputs: Vec<OutputId> = self.outputs.keys().copied().collect();
        for out_id in tracked_outputs {
            let active_empty_ws = self.wm.outputs.get(&out_id).and_then(|out| {
                (!out.overview
                    && !world_active
                    && self
                        .wm
                        .workspaces
                        .get(&out.active_workspace)
                        .is_some_and(glyph_wm::Workspace::is_empty))
                .then_some(out.active_workspace)
            });
            let mut snap_redraw = false;
            if let Some(out_state) = self.outputs.get_mut(&out_id) {
                match active_empty_ws {
                    Some(ws_id) => {
                        if out_state.empty_cue_workspace != Some(ws_id) {
                            out_state.empty_cue_workspace = Some(ws_id);
                            if anim_enabled {
                                // Start at 0.0 on the entry tick so a stale idle `dt` cannot jump
                                // the fade halfway; the continuous poll frames ease smoothly up.
                                out_state.empty_cue_opacity = 0.0;
                                animating = true;
                            } else {
                                out_state.empty_cue_opacity = 1.0;
                                snap_redraw = true;
                            }
                        } else if !anim_enabled {
                            if (out_state.empty_cue_opacity - 1.0).abs() > f32::EPSILON {
                                out_state.empty_cue_opacity = 1.0;
                                snap_redraw = true;
                            }
                        } else if out_state.empty_cue_opacity < 1.0 {
                            let prev = out_state.empty_cue_opacity;
                            let next =
                                prev + (1.0 - prev) * (1.0 - (-EMPTY_CUE_FADE_RATE * dt).exp());
                            if (dt > 0.0 && next == prev) || 1.0 - next <= EMPTY_CUE_SNAP {
                                out_state.empty_cue_opacity = 1.0;
                                snap_redraw = true;
                            } else {
                                out_state.empty_cue_opacity = next;
                                animating = true;
                            }
                        }
                    }
                    None => {
                        out_state.empty_cue_workspace = None;
                        out_state.empty_cue_opacity = 0.0;
                    }
                }
            }
            if snap_redraw {
                self.screens.mark_redraw(out_id);
            }
        }

        if self.palette.is_open() {
            let scroll_moved = if anim_enabled {
                self.palette.step_scroll(dt)
            } else {
                self.palette.snap_scroll()
            };
            if scroll_moved {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
                if anim_enabled {
                    animating = true;
                }
            }
        }

        animating
    }

    pub(super) fn tick_and_schedule(&mut self, event_loop: &ActiveEventLoop) {
        if !self.prev_control_flow_poll {
            // We woke from an idle `Wait`/`WaitUntil` pause: mark the next frame on every output
            // as `after_idle` so the idle gap never counts as frame-pacing jank.
            for out in self.outputs.values_mut() {
                out.continuous_frame = false;
            }
        }
        let had_window_event = std::mem::take(&mut self.had_window_event);

        let tick_t0 = Instant::now();
        let now = tick_t0;
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        self.last_tick = now;

        self.reap_tracked_apps();
        let fleet_dirty = self.fleet_dirty.swap(false, Ordering::AcqRel);
        if fleet_dirty {
            // Peer hosts' groups follow the fleet: a host that left takes its groups along,
            // except one with an open window, which stays and says it is down.
            let next = self.fleet.host_groups();
            for (host, groups, up) in
                crate::fleet_bridge::host_group_changes(&self.remote_hosts, &next)
            {
                self.host_groups_changed(&host, &groups, up);
            }
            self.remote_hosts = next.into_iter().map(|(h, _)| h).collect();
            self.drain_fleet_replies();
        }
        if fleet_dirty && self.palette.is_open() {
            self.hydrate_palette_dynamic();
        }
        if fleet_dirty && self.spawn_modal.is_open() {
            self.sync_spawn_modal_live_data();
        }
        self.flush_completed_gpu_releases();
        if let Some(text) = self
            .clipboard
            .as_mut()
            .and_then(HostClipboard::take_host_update)
        {
            self.wayland
                .send(glyph_wayland::WaylandCommand::SetSelection { text });
        }
        let clipboard_reads_dirty = self.drain_clipboard_reads();
        let live_tree = crate::live::tree::tick();
        for verdict in &live_tree.verdicts {
            log::info!(
                "glyph-host: live edit {} ({} fn(s), {:.0} ms): {}",
                verdict.rung.as_str(),
                verdict.fns,
                verdict.work_ms,
                verdict
                    .reasons
                    .first()
                    .map_or_else(|| verdict.items.join(", "), Clone::clone)
            );
            if let Some(srv) = self.control_server.as_ref() {
                srv.broadcast_event(&glyph_port::WmEvent::LiveTreeEdit {
                    seq: verdict.seq,
                    at_ms: verdict.at_ms,
                    rung: verdict.rung.as_str().to_owned(),
                    applied: verdict.applied,
                    files: verdict.files.clone(),
                    items: verdict.items.clone(),
                    reasons: verdict.reasons.clone(),
                    fns: verdict.fns,
                    work_ms: verdict.work_ms,
                    total_ms: verdict.total_ms,
                    verified: verdict.verified,
                    interim: verdict.interim,
                });
            }
        }
        if live_tree.redraw {
            self.screens.mark_redraw_all();
        }
        if live_tree.restart_due {
            // Leave through the normal exit, which saves the layout; `run_stage` restarts.
            event_loop.exit();
        }
        // Guests whose frame calls faulted since the last tick: tell event subscribers.
        let live_faulted = self.flush_live_fault_events();
        let watchers_dirty = self.drain_watchers() | live_tree.redraw | live_faulted;
        // Run `drain_control_requests` BEFORE recording this turn's wake so read-only `Inspect`
        // queries on an idle compositor honestly observe `wake_hz == 0.0` rather than counting
        // their own probe wakeup.
        let (ctrl_handled, ctrl_mutated) = self.drain_control_requests();
        if ctrl_mutated {
            self.sync_macos_option_as_alt();
        }

        let providers_t0 = Instant::now();
        let wayland_events = self.drain_wayland_events();
        let ring_events = self.drain_frame_ring_events();
        let mut wayland_frame_requested = false;
        for provider in self.providers.values_mut() {
            if let HostProvider::Wayland(w) = provider {
                wayland_frame_requested |= w.take_frame_requested();
            }
        }
        // Flush any due debounced content-zoom PTY resizes before polling providers.
        let mut zoom_resize_flushed = false;
        for provider in self.providers.values_mut() {
            zoom_resize_flushed |= provider.flush_debounced_resize(now);
        }
        // Upload/import frames BEFORE `poll_providers` so failed GPU imports cancel their pending
        // commit/ack before `WmState` observes them.
        let pixels_uploaded = self.upload_provider_pixels();
        let providers_dirty = self.poll_providers(dt)
            || wayland_events
            || ring_events
            || wayland_frame_requested
            || zoom_resize_flushed;
        let fleet_spawn_dirty = self.drain_fleet_spawn_events();
        let repo_loads_dirty = self.drain_pending_repo_loads();
        self.drain_wm_effects();
        let terminals_dirty = self.sync_terminals();

        let non_anim_dirty = providers_dirty
            || clipboard_reads_dirty
            || pixels_uploaded
            || fleet_dirty
            || fleet_spawn_dirty
            || repo_loads_dirty
            || watchers_dirty
            || terminals_dirty
            || ctrl_mutated
            || self.screens.any_needs_redraw();

        // When an animation is already paced for a future display-refresh deadline and this
        // `about_to_wait` is solely the immediate post-`RedrawRequested` tail with no new input
        // or provider activity, sleep until `next_anim_frame_at` instead of busy-spinning.
        let defer_paced_anim = self.next_anim_frame_at.is_some_and(|due| now < due)
            && !non_anim_dirty
            && self.deferred_live_effects.is_empty();

        let (
            live_phase_dirty,
            animating,
            offscreen_rendered,
            any_provider_animating,
            kill_expired,
            kill_arm_active,
            kill_window_animating,
            autosave_ran,
        ) = if defer_paced_anim {
            self.flush_provider_outboxes();
            self.flush_completed_gpu_releases();
            let kill_expired = self.kill_arm.expire_if_due(now);
            let kill_arm_active = self.kill_arm.is_active(now);
            let kill_window_animating = self.kill_arm.is_window_armed(now, |target, id| {
                self.terminal_surface(target, id).is_some()
            });
            let autosave_ran = self.autosave.take_if_due(now);
            if autosave_ran {
                self.save_state_now();
            }
            (
                false,
                self.prev_control_flow_poll,
                false,
                false,
                kill_expired,
                kill_arm_active,
                kill_window_animating,
                autosave_ran,
            )
        } else {
            let frame_interval = self.screens.min_frame_interval();
            let anim_dt = if self.prev_control_flow_poll {
                now.duration_since(self.last_anim_tick)
                    .as_secs_f32()
                    .clamp(0.0, 0.1)
            } else {
                // Waking from idle into a new animation: seed at most one display frame so the
                // opening ease frame never jumps past a long idle gap.
                dt.min(frame_interval.as_secs_f32())
            };
            self.last_anim_tick = now;

            // Phase 1 & 2: Resident-program `on_tick` + deferred render-phase effects -> immediate
            // bounded micro-drain reconcile (cap = 3 passes) BEFORE `step_animations` & Phase 3!
            let mut live_phase_dirty = false;
            if cfg!(relax) {
                let mut phase2_batch = std::mem::take(&mut self.deferred_live_effects);
                if self.live.has_active_hook(glyph_live_api::HookKind::Tick) {
                    let tick_snap = self.build_live_snapshot(None, anim_dt);
                    let (tick_fx, wants_tick) = self.live.run_ticks(tick_snap);
                    self.live_tick_wants_tick = wants_tick;
                    phase2_batch.extend(tick_fx);
                    live_phase_dirty |= self.flush_live_fault_events();
                } else {
                    self.live_tick_wants_tick = false;
                }
                if !phase2_batch.is_empty() {
                    let summary = self.reconcile_live_effects(phase2_batch);
                    live_phase_dirty |= summary.need_redraw;
                }
            }

            // A glyph atlas that ran out of room is rebuilt at the start of a frame, and a
            // still screen draws none: frames are kept coming until it is.
            let atlas_pending = self.atlas_rebuild_wants_frames(now);
            let animating = self.step_animations(anim_dt) || atlas_pending;
            let offscreen_rendered = self.render_offscreen_providers();
            // Flush immediate outbox commands and any already-completed GPU buffer releases.
            self.flush_provider_outboxes();
            self.flush_completed_gpu_releases();
            let any_provider_animating = self.providers.values().any(HostProvider::is_animating);

            let kill_expired = self.kill_arm.expire_if_due(now);
            let kill_arm_active = self.kill_arm.is_active(now);
            let kill_window_animating = self.kill_arm.is_window_armed(now, |target, id| {
                self.terminal_surface(target, id).is_some()
            });

            let autosave_ran = self.autosave.take_if_due(now);
            if autosave_ran {
                self.save_state_now();
            }
            (
                live_phase_dirty,
                animating,
                offscreen_rendered,
                any_provider_animating,
                kill_expired,
                kill_arm_active,
                kill_window_animating,
                autosave_ran,
            )
        };

        let providers_ms = providers_t0.elapsed().as_secs_f64() * 1000.0;
        let tick_ms = (tick_t0.elapsed().as_secs_f64() * 1000.0 - providers_ms).max(0.0);
        if !defer_paced_anim {
            self.last_tick_phase_ms = tick_ms;
            self.last_providers_phase_ms = providers_ms;
        }

        let redraw_needed = if defer_paced_anim {
            kill_expired
        } else {
            providers_dirty
                || clipboard_reads_dirty
                || animating
                || offscreen_rendered
                || pixels_uploaded
                || any_provider_animating
                || fleet_dirty
                || fleet_spawn_dirty
                || repo_loads_dirty
                || watchers_dirty
                || terminals_dirty
                || live_phase_dirty
                || self.live_wants_tick()
                || kill_expired
                || kill_arm_active
        };
        if redraw_needed {
            self.screens.mark_redraw_all();
        }

        let only_readonly_control =
            ctrl_handled && !ctrl_mutated && !had_window_event && !redraw_needed && !autosave_ran;
        if !only_readonly_control && !defer_paced_anim {
            self.metrics.record_wake(now);
        }

        // Active animations and live guests pace strictly to display refresh via
        // `ControlFlow::WaitUntil(next_anim_frame_at)` — never uncapped `ControlFlow::Poll` —
        // and settle cleanly to `ControlFlow::Wait` (0 Hz / 0% CPU) once idle.
        let will_animate =
            animating || any_provider_animating || kill_window_animating || self.live_wants_tick();
        self.prev_control_flow_poll = will_animate;
        let anim_deadline = if will_animate {
            if defer_paced_anim {
                self.next_anim_frame_at
            } else {
                let frame_interval = self.screens.min_frame_interval();
                let next_due = next_paced_deadline(self.next_anim_frame_at, now, frame_interval);
                self.next_anim_frame_at = Some(next_due);
                Some(next_due)
            }
        } else {
            self.next_anim_frame_at = None;
            None
        };

        let kill_arm_deadline = self
            .kill_arm
            .next_deadline()
            .map(|d| (now + Duration::from_millis(33)).min(d));
        let zoom_resize_deadline = self
            .providers
            .values()
            .filter_map(HostProvider::next_resize_deadline)
            .min();
        let wait_deadline = [
            self.autosave.next_deadline(),
            kill_arm_deadline,
            zoom_resize_deadline,
            self.atlas_rebuild_deadline(now),
        ]
        .into_iter()
        .flatten()
        .min();

        let flow = decide_control_flow(
            now,
            anim_deadline,
            self.in_flight_gpu_callbacks.load(Ordering::Acquire),
            wait_deadline,
        );
        event_loop.set_control_flow(flow);
    }
}

/// Compute the next drift-free animation deadline aligned to `frame_interval`.
pub(crate) fn next_paced_deadline(
    prev_due: Option<Instant>,
    now: Instant,
    frame_interval: Duration,
) -> Instant {
    match prev_due {
        Some(prev) if prev <= now => {
            let stepped = prev + frame_interval;
            if stepped > now {
                stepped
            } else {
                now + frame_interval
            }
        }
        Some(prev) => prev,
        None => now + frame_interval,
    }
}

/// Choose the event-loop [`ControlFlow`] for the next turn: always bounded `WaitUntil` while
/// animating, draining GPU callbacks, or awaiting a timer, and `Wait` when idle (never `Poll`).
pub(crate) fn decide_control_flow(
    now: Instant,
    anim_deadline: Option<Instant>,
    in_flight_gpu_callbacks: usize,
    wait_deadline: Option<Instant>,
) -> ControlFlow {
    let gpu_deadline = (in_flight_gpu_callbacks > 0).then(|| now + Duration::from_millis(2));
    match [anim_deadline, gpu_deadline, wait_deadline]
        .into_iter()
        .flatten()
        .min()
    {
        Some(deadline) => ControlFlow::WaitUntil(deadline),
        None => ControlFlow::Wait,
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn animation_pacing_uses_wait_until_and_never_enters_poll() {
        let now = Instant::now();
        let interval = Duration::from_nanos(8_333_333); // 120 Hz
        let anim_due = next_paced_deadline(None, now, interval);
        assert_eq!(anim_due, now + interval);

        let flow = decide_control_flow(now, Some(anim_due), 0, None);
        assert_eq!(flow, ControlFlow::WaitUntil(anim_due));
        assert_ne!(flow, ControlFlow::Poll);

        // Earlier wait_deadline or 2ms GPU callback preempts a later animation deadline.
        let earlier = now + Duration::from_millis(3);
        assert_eq!(
            decide_control_flow(now, Some(anim_due), 0, Some(earlier)),
            ControlFlow::WaitUntil(earlier)
        );
        assert_eq!(
            decide_control_flow(now, Some(anim_due), 1, Some(earlier)),
            ControlFlow::WaitUntil(now + Duration::from_millis(2))
        );

        // Once settled, falls straight back to 0 Hz Wait.
        assert_eq!(decide_control_flow(now, None, 0, None), ControlFlow::Wait);
    }

    #[test]
    fn next_paced_deadline_keeps_cadence_without_drifting_backwards() {
        let t0 = Instant::now();
        let interval = Duration::from_millis(16);
        let d1 = next_paced_deadline(None, t0, interval);
        assert_eq!(d1, t0 + interval);
        // Waking 1ms after d1 steps from d1 (drift-free).
        let d2 = next_paced_deadline(Some(d1), d1 + Duration::from_millis(1), interval);
        assert_eq!(d2, d1 + interval);
        // If stalled > 1 full interval, resyncs cleanly from `now`.
        let stalled = d1 + Duration::from_millis(50);
        let d3 = next_paced_deadline(Some(d1), stalled, interval);
        assert_eq!(d3, stalled + interval);
    }
}
