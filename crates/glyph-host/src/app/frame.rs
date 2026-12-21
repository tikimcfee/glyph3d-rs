//! The per-frame tick: poll providers, apply WM effects, animate cameras, schedule the
//! next frame.

use super::*;

/// Coalesce duplicate `WmEffect::ConfigureWindow` effects per [`SurfaceId`] in one drain batch
/// (keeping the last configure — preserving final size, serial, and any `resizing: false` release
/// transition — and dropping configures for surfaces closed later in the same batch) AND deliver
/// every surviving `ConfigureWindow` before the first `FocusChanged` so `Role::Attach`
/// `ExplicitFocus` never fires with stale `desired_cells`.
pub(super) fn coalesce_and_order_wm_effects(effects: Vec<WmEffect>) -> Vec<WmEffect> {
    if effects.len() <= 1 {
        return effects;
    }
    let mut last_configure_idx: HashMap<SurfaceId, usize> = HashMap::new();
    let mut closed_after: HashMap<SurfaceId, usize> = HashMap::new();
    for (idx, effect) in effects.iter().enumerate() {
        match effect {
            WmEffect::ConfigureWindow { surface, .. } => {
                last_configure_idx.insert(*surface, idx);
            }
            WmEffect::CloseSurface { surface, .. } => {
                closed_after.insert(*surface, idx);
            }
            _ => {}
        }
    }

    let mut kept = Vec::with_capacity(effects.len());
    for (idx, effect) in effects.into_iter().enumerate() {
        if let WmEffect::ConfigureWindow { surface, .. } = &effect {
            if last_configure_idx.get(surface) != Some(&idx) {
                continue;
            }
            if closed_after
                .get(surface)
                .is_some_and(|&close_idx| close_idx > idx)
            {
                continue;
            }
        }
        kept.push(effect);
    }

    let Some(first_focus) = kept
        .iter()
        .position(|e| matches!(e, WmEffect::FocusChanged { .. }))
    else {
        return kept;
    };
    let has_configure_after_focus = kept[first_focus + 1..]
        .iter()
        .any(|e| matches!(e, WmEffect::ConfigureWindow { .. }));
    if !has_configure_after_focus {
        return kept;
    }

    let mut ordered = Vec::with_capacity(kept.len());
    let mut tail = Vec::with_capacity(kept.len() - first_focus);
    let mut iter = kept.into_iter();
    for _ in 0..first_focus {
        if let Some(effect) = iter.next() {
            ordered.push(effect);
        }
    }
    for effect in iter {
        if matches!(effect, WmEffect::ConfigureWindow { .. }) {
            ordered.push(effect);
        } else {
            tail.push(effect);
        }
    }
    ordered.extend(tail);
    ordered
}

impl StageApp {
    /// The `OutputId` hosting `win_id`, if it currently lives on a workspace.
    pub(super) fn output_of_window(&self, win_id: WindowId) -> Option<OutputId> {
        let ws_id = self.wm.window_workspace.get(&win_id)?;
        self.wm.workspaces.get(ws_id).map(|ws| ws.output)
    }

    /// The `OutputId` currently showing `surface` (`WmState::window_shown`), or `None` if hidden
    /// (inactive workspace or inactive tab) or unmapped.
    pub(super) fn shown_output_of_surface(&self, surface: SurfaceId) -> Option<OutputId> {
        let &win_id = self.wm.surface_window.get(&surface)?;
        if !self.wm.window_shown(win_id) {
            return None;
        }
        self.output_of_window(win_id)
    }

    /// Clear pending `key_to_present` / `cells_to_present` latency stamps on every terminal
    /// belonging to `output_id` (called when `output_id` becomes occluded, resizes to `0x0`, or
    /// enters acquire-hold so a commit that landed before hiding never records hidden duration
    /// upon reveal).
    pub(super) fn clear_pending_latencies_for_output(&mut self, output_id: OutputId) {
        let sids: Vec<SurfaceId> = self
            .wm
            .windows
            .iter()
            .filter(|(&win_id, _)| self.output_of_window(win_id) == Some(output_id))
            .map(|(_, win)| win.surface)
            .collect();
        for sid in sids {
            if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) {
                term.clear_pending_latencies();
            }
        }
    }

    /// Clear pending `key_to_present` / `cells_to_present` latency stamps on every terminal on
    /// `output_id` that is currently hidden (`!WmState::window_shown`, e.g. after switching
    /// workspaces, leaving Overview/Perspective, or switching away from a tab).
    pub(super) fn clear_pending_latencies_for_hidden_on_output(&mut self, output_id: OutputId) {
        let sids: Vec<SurfaceId> = self
            .wm
            .windows
            .iter()
            .filter(|(&win_id, _)| {
                self.output_of_window(win_id) == Some(output_id) && !self.wm.window_shown(win_id)
            })
            .map(|(_, win)| win.surface)
            .collect();
        for sid in sids {
            if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) {
                term.clear_pending_latencies();
            }
        }
    }

    /// Mark `surface`'s owning output for redraw iff its window is currently shown there
    /// (`WmState::window_shown`). Returns `true` when a renderable output was marked dirty.
    pub(super) fn mark_surface_output_if_shown(&mut self, surface: SurfaceId) -> bool {
        let Some(output_id) = self.shown_output_of_surface(surface) else {
            return false;
        };
        self.screens.mark_redraw(output_id);
        self.screens.needs_redraw(output_id)
    }

    /// Whether `output_id` currently displays an expanded Dock sidebar (the collapsed edge
    /// pull-tab renders only `has_notice`, never window titles, urgency, or lists).
    pub(super) fn output_has_expanded_dock(&self, output_id: OutputId) -> bool {
        if self.dock.config().collapsed {
            return false;
        }
        match self.outputs.get(&output_id) {
            Some(state) => self
                .wm
                .layers
                .get(&state.hud.dock)
                .is_none_or(|layer| layer.visible),
            None => true,
        }
    }

    /// Whether `output_id` currently displays its Minimap overlay.
    fn output_has_visible_minimap(&self, output_id: OutputId) -> bool {
        if !self.dock.config().minimap_visible {
            return false;
        }
        match self.outputs.get(&output_id) {
            Some(state) => self
                .wm
                .layers
                .get(&state.hud.minimap)
                .is_none_or(|layer| layer.visible),
            None => true,
        }
    }

    /// Whether the dock `GROUPS` machine section hosting `target` is currently folded.
    fn terminal_machine_collapsed(&self, target: &term_session::Target) -> bool {
        match target {
            term_session::Target::BusStream { host, .. } => self.dock.is_machine_collapsed(host),
            _ => {
                let local_name = self
                    .local_host_name()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "local".to_owned());
                self.dock.is_machine_collapsed(&local_name)
            }
        }
    }

    /// Mark ONLY the output(s) that actually display a window's updated metadata (`title`,
    /// `urgent`, or `constraints`), never waking unrelated outputs while never dropping a real
    /// titlebar, tab-strip, minimap, or dock update.
    pub(super) fn mark_outputs_for_window_meta(
        &mut self,
        win_id: WindowId,
        surface: SurfaceId,
        title_changed: bool,
        urgent_changed: bool,
        constraints_changed: bool,
    ) -> bool {
        if !title_changed && !urgent_changed && !constraints_changed {
            return false;
        }
        let owner_out = self.output_of_window(win_id);
        let win_shown = self.wm.window_shown(win_id);
        // Active tab titlebars display all sibling tab titles, so a title change on an inactive
        // tab must redraw its owning output whenever a sibling tab is shown there.
        let tab_title_shown = title_changed
            && (win_shown
                || self
                    .wm
                    .tab_siblings(win_id)
                    .into_iter()
                    .any(|sib| self.wm.window_shown(sib)));
        let is_focused = self.wm.seat.keyboard_focus == Some(win_id);
        let workspace_tab = self.dock.active_tab() == DockTab::Workspace;
        let has_live_render = self.has_live_render_work();
        let active_overlay_out = self.active_overlay_output();

        // Open terminal rows appear in `GROUPS` on every expanded Workspace dock unless their
        // machine section is collapsed; their displayed title reads `win.title` only when not
        // listed in `terms.snapshot` (otherwise `TermInfo.label`/`title`), while `urgent` always
        // highlights the row border/bar.
        let (is_terminal, group_row_uses_win_title, group_row_shows_urgent) =
            match self.providers.get(&surface) {
                Some(HostProvider::Terminal(term)) => {
                    let machine_open = !self.terminal_machine_collapsed(term.target());
                    let listed_in_snapshot = self
                        .terms
                        .terminals_of(term.target())
                        .iter()
                        .any(|info| info.id == term.id());
                    (true, machine_open && !listed_in_snapshot, machine_open)
                }
                _ => (false, false, false),
            };

        let all_outputs: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
        let mut marked_any = false;
        for out_id in all_outputs {
            let is_owner = owner_out == Some(out_id);
            let expanded_dock = self.output_has_expanded_dock(out_id);

            let shown_on_owner = is_owner
                && (tab_title_shown || (win_shown && (urgent_changed || constraints_changed)));
            let shown_in_minimap =
                is_owner && urgent_changed && self.output_has_visible_minimap(out_id);
            let shown_in_dock_footer = expanded_dock && title_changed && is_focused;
            let shown_in_dock_workspace = expanded_dock
                && workspace_tab
                && ((is_owner && urgent_changed)
                    || (is_owner && !is_terminal && (title_changed || urgent_changed))
                    || (is_terminal
                        && ((title_changed && group_row_uses_win_title)
                            || (urgent_changed && group_row_shows_urgent))));
            let shown_in_live_hud = has_live_render
                && (title_changed || urgent_changed)
                && (is_owner || active_overlay_out == Some(out_id));

            if shown_on_owner
                || shown_in_minimap
                || shown_in_dock_footer
                || shown_in_dock_workspace
                || shown_in_live_hud
            {
                self.screens.mark_redraw(out_id);
                marked_any |= self.screens.needs_redraw(out_id);
            }
        }
        marked_any
    }

    #[cfg(test)]
    pub(super) fn poll_providers(&mut self, dt_secs: f32) -> bool {
        self.poll_providers_with_news(dt_secs).0
    }

    /// Pump and poll EVERY provider (never gating out any session when woken). Returns
    /// `(any_changed, polled_term_news)` where `polled_term_news` lists live terminal surfaces
    /// whose `poll()` took any news from `term-session` (`session.pump() == true`).
    pub(super) fn poll_providers_with_news(&mut self, dt_secs: f32) -> (bool, Vec<SurfaceId>) {
        let mut any_changed = false;
        let mut messages = Vec::new();
        let mut polled_term_news = Vec::new();
        for (&sid, provider) in &mut self.providers {
            messages.extend(provider.as_provider_mut().poll(dt_secs));
            if let HostProvider::Terminal(term) = provider {
                if term.take_session_news() {
                    polled_term_news.push(sid);
                }
            }
        }

        let mut unregistered = Vec::new();
        let mut hovered_surface_committed = false;
        for msg in messages {
            match msg {
                SurfaceMessage::Register { surface, .. } => {
                    any_changed |= self.mark_surface_output_if_shown(surface);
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
                    // `WmState::commit_surface` pushes `WmEffect::Damage { output }` only when
                    // the window is currently shown (or layout inputs changed); hidden /
                    // inactive-workspace / inactive-tab commits damage zero outputs.
                    if self
                        .wm
                        .commit_surface(surface, ack_configure, committed_size)
                    {
                        any_changed = true;
                    }
                    // Clear terminal latency stamps for hidden or non-renderable outputs so a
                    // screen arriving while hidden/occluded never spikes `cells_to_present` when
                    // revealed later.
                    let is_shown_renderable = self
                        .shown_output_of_surface(surface)
                        .is_some_and(|out_id| self.screens.is_output_renderable(out_id));
                    if !is_shown_renderable {
                        if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&surface)
                        {
                            term.clear_pending_latencies();
                        }
                    }
                }
                SurfaceMessage::UpdateMeta {
                    surface,
                    title,
                    urgent,
                    constraints,
                } => {
                    if let Some(&win_id) = self.wm.surface_window.get(&surface) {
                        let (title_changed, urgent_changed, constraints_changed) =
                            if let Some(win) = self.wm.windows.get_mut(&win_id) {
                                let tc = title.as_ref().is_some_and(|t| *t != win.title);
                                let uc = urgent.is_some_and(|u| u != win.flags.urgent);
                                let cc = constraints.is_some_and(|c| c != win.constraints);
                                if let Some(t) = title {
                                    win.title = t;
                                }
                                if let Some(u) = urgent {
                                    win.flags.urgent = u;
                                }
                                (tc, uc, cc)
                            } else {
                                (false, false, false)
                            };
                        if constraints_changed {
                            if let Some(c) = constraints {
                                self.wm.set_window_constraints(win_id, c);
                            }
                        }
                        if title_changed || urgent_changed || constraints_changed {
                            any_changed |= self.mark_outputs_for_window_meta(
                                win_id,
                                surface,
                                title_changed,
                                urgent_changed,
                                constraints_changed,
                            );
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

        (any_changed, polled_term_news)
    }

    /// Grant `frame_presented()` at once for any shown terminal on a renderable output whose
    /// live session delivered news on this tick without scheduling a redraw/present (for
    /// example: a frozen `"Closing."` / reconnecting view consuming live `CELLS` frames without
    /// committing, or a scrollback `VIEW` A -> B -> A roundtrip leaving the visible screen
    /// unchanged). Hidden terminals (inactive workspace/tab) and terminals on occluded, `0x0`,
    /// or acquire-held outputs receive NOTHING so they remain at 0 Hz until revealed or
    /// recovered.
    pub(super) fn grant_shown_terminals_without_present(&mut self, candidates: &[SurfaceId]) {
        for &sid in candidates {
            let Some(out_id) = self.shown_output_of_surface(sid) else {
                continue;
            };
            if !self.screens.is_output_renderable(out_id) || self.screens.needs_redraw(out_id) {
                continue;
            }
            if let Some(HostProvider::Terminal(term)) = self.providers.get(&sid) {
                term.frame_presented();
            }
        }
    }

    pub(super) fn drain_wm_effects(&mut self) {
        self.drain_wm_effects_inner(false);
    }

    fn drain_wm_effects_inner(&mut self, unpaced: bool) {
        let effects = coalesce_and_order_wm_effects(self.wm.drain_effects());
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
                    self.clear_pending_latencies_for_hidden_on_output(output);
                    if let Some(ctrl) = &self.control_server {
                        ctrl.broadcast_event(&WmEvent::WorkspaceChanged { output, workspace });
                    }
                    if unpaced {
                        self.screens.mark_redraw_unpaced(output);
                    } else {
                        self.screens.mark_redraw(output);
                    }
                }
                WmEffect::ProjectionChanged { output, projection } => {
                    self.projection_changed(output, projection)
                }
                WmEffect::OverviewChanged { output, overview } => {
                    self.overview_changed(output, overview)
                }
                WmEffect::WorkingAreaChanged { output, .. } => {
                    self.sync_camera_for_output(output);
                    if unpaced {
                        self.screens.mark_redraw_unpaced(output);
                    } else {
                        self.screens.mark_redraw(output);
                    }
                }
                WmEffect::Damage { output } => {
                    if unpaced {
                        self.screens.mark_redraw_unpaced(output);
                    } else {
                        self.screens.mark_redraw(output);
                    }
                }
            }
        }
    }

    /// Cancel any active or pending window drag/resize in both [`DragController`] and [`WmState`],
    /// draining the resulting `ConfigureWindow { resizing: false }` effects immediately.
    /// Returns `true` if a drag was active.
    pub(super) fn cancel_window_drag(&mut self) -> bool {
        let was_active = self.drag.is_active();
        self.drag.cancel();
        let wm_cancelled = self.wm.cancel_resize_drag();
        if wm_cancelled {
            self.drain_wm_effects();
        }
        was_active || wm_cancelled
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
        if self.drag.is_resizing() && !self.wm.has_active_resize_drag() {
            self.drag.cancel();
        }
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
                let prev_hidden = !self.wm.window_shown(prev_win);
                if let Some(p) = self.providers.get_mut(&prev_sid) {
                    if prev_hidden {
                        if let HostProvider::Terminal(term) = p {
                            term.clear_pending_latencies();
                        }
                    }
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
                let all_outputs: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
                for out_id in all_outputs {
                    self.clear_pending_latencies_for_hidden_on_output(out_id);
                }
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
        if !overview {
            self.clear_pending_latencies_for_hidden_on_output(output);
        }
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
            self.screens.snap_camera(out_id);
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
        self.screens.snap_camera(out_id);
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

        let Some((logical_size, target_cam_ref)) = self.screens.camera_target_info(out_id) else {
            return;
        };
        let fov_y = target_cam_ref.fov_y;
        let cur_yaw = target_cam_ref.yaw;
        let cur_pitch = target_cam_ref.pitch;
        let cur_distance = target_cam_ref.distance;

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
                if let Some(target_cam) = self.screens.target_camera_mut(out_id) {
                    target_cam.projection = CameraProjection::Ortho;
                    target_cam.target = target;
                    target_cam.zoom = zoom;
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
                    if let Some(target_cam) = self.screens.target_camera_mut(out_id) {
                        target_cam.projection = CameraProjection::Perspective;
                        target_cam.zoom = 1.0;
                        target_cam.yaw = yaw;
                        target_cam.pitch = pitch;
                        target_cam.distance = distance;
                        target_cam.target = target;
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
                    if let Some(target_cam) = self.screens.target_camera_mut(out_id) {
                        target_cam.projection = CameraProjection::Perspective;
                        target_cam.zoom = 1.0;
                        target_cam.target = target;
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
                    if let Some(target_cam) = self.screens.target_camera_mut(out_id) {
                        let near = target_cam.near;
                        let far = target_cam.far;
                        *target_cam = landing;
                        target_cam.near = near;
                        target_cam.far = far;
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
                self.drain_wm_effects_inner(true);
            }
            let (anim_moved, moved_outputs) =
                self.animator
                    .sync_and_step_outputs(&self.wm, dt, self.drag.active_window());
            for out_id in moved_outputs {
                self.screens.mark_redraw_unpaced(out_id);
            }
            let mut step_anim = wm_moved | anim_moved;
            if let Some(ws_id) = self.drag.direct_snap_workspace().or_else(|| {
                self.dock
                    .is_resizing()
                    .then(|| self.wm.active_workspace())
                    .flatten()
            }) {
                if self.animator.snap_workspace(&self.wm, ws_id) {
                    step_anim = true;
                    if let Some(ws) = self.wm.workspaces.get(&ws_id) {
                        self.screens.mark_redraw_unpaced(ws.output);
                    }
                }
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
            if anim_enabled && !snap_for_dock_drag {
                if self.screens.step_camera(out_id, dt) {
                    animating = true;
                }
            } else {
                self.screens.snap_camera(out_id);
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
            let mut cue_redraw = false;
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
                                cue_redraw = true;
                            } else {
                                out_state.empty_cue_opacity = 1.0;
                                cue_redraw = true;
                            }
                        } else if !anim_enabled {
                            if (out_state.empty_cue_opacity - 1.0).abs() > f32::EPSILON {
                                out_state.empty_cue_opacity = 1.0;
                                cue_redraw = true;
                            }
                        } else if out_state.empty_cue_opacity < 1.0 {
                            let prev = out_state.empty_cue_opacity;
                            let next =
                                prev + (1.0 - prev) * (1.0 - (-EMPTY_CUE_FADE_RATE * dt).exp());
                            if (dt > 0.0 && next == prev) || 1.0 - next <= EMPTY_CUE_SNAP {
                                out_state.empty_cue_opacity = 1.0;
                                cue_redraw = true;
                            } else {
                                out_state.empty_cue_opacity = next;
                                animating = true;
                                cue_redraw = true;
                            }
                        }
                    }
                    None => {
                        out_state.empty_cue_workspace = None;
                        out_state.empty_cue_opacity = 0.0;
                    }
                }
            }
            if cue_redraw {
                self.screens.mark_redraw_unpaced(out_id);
            }
        }

        if self.palette.is_open() {
            let (moved, still_animating) = if anim_enabled {
                self.palette.step_scroll(dt)
            } else {
                (self.palette.snap_scroll(), false)
            };
            if moved || still_animating {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw_unpaced(out_id);
                }
            }
            if still_animating {
                animating = true;
            }
        }
        if self.settings.is_open() {
            let (moved, still_animating) = if anim_enabled {
                self.settings.step_scroll(dt)
            } else {
                (self.settings.snap_scroll(), false)
            };
            if moved || still_animating {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw_unpaced(out_id);
                }
            }
            if still_animating {
                animating = true;
            }
        }
        if self.guide.is_open() {
            let (moved, still_animating) = if anim_enabled {
                self.guide.step_scroll(dt)
            } else {
                (self.guide.snap_scroll(), false)
            };
            if moved || still_animating {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw_unpaced(out_id);
                }
            }
            if still_animating {
                animating = true;
            }
        }
        if self.viewer.is_open() {
            let (moved, still_animating) = if anim_enabled {
                self.viewer.step_scroll(dt)
            } else {
                (self.viewer.snap_scroll(), false)
            };
            if moved || still_animating {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw_unpaced(out_id);
                }
            }
            if still_animating {
                animating = true;
            }
        }
        {
            let (moved, still_animating) = if anim_enabled {
                self.dock.step_scroll(dt)
            } else {
                (self.dock.snap_scroll(), false)
            };
            if moved || still_animating {
                self.screens.mark_redraw_all_unpaced();
            }
            if still_animating {
                animating = true;
            }
        }

        animating
    }

    pub(super) fn tick_and_schedule(&mut self, event_loop: &ActiveEventLoop) {
        let (flow, should_exit) = self.tick_frame(Instant::now());
        if should_exit {
            // Leave through the normal exit, which saves the layout; `run_stage` restarts.
            event_loop.exit();
        }
        event_loop.set_control_flow(flow);
    }

    /// Execute one per-frame tick at `now`, returning `(ControlFlow, should_exit)`.
    /// Separated from `ActiveEventLoop` so headless tests drive the exact production tick path.
    pub(super) fn tick_frame(&mut self, now: Instant) -> (ControlFlow, bool) {
        self.screens.set_tick_now(Some(now));
        let res = self.tick_frame_inner(now);
        self.screens.set_tick_now(None);
        res
    }

    fn tick_frame_inner(&mut self, now: Instant) -> (ControlFlow, bool) {
        if !self.prev_control_flow_poll {
            // We woke from an idle `Wait`/`WaitUntil` pause: mark the next frame on every output
            // as `after_idle` so the idle gap never counts as frame-pacing jank.
            for out in self.outputs.values_mut() {
                out.continuous_frame = false;
            }
        }
        let had_window_event = std::mem::take(&mut self.had_window_event);

        let tick_t0 = Instant::now();
        let dt = now
            .saturating_duration_since(self.last_tick)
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
        let should_exit = live_tree.restart_due;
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
        let _wayland_events = self.drain_wayland_events();
        let _ring_events = self.drain_frame_ring_events();
        let mut wayland_frame_surfaces = Vec::new();
        for (&sid, provider) in &mut self.providers {
            if let HostProvider::Wayland(w) = provider {
                if w.take_frame_requested() {
                    wayland_frame_surfaces.push(sid);
                }
            }
        }
        for sid in wayland_frame_surfaces {
            self.mark_surface_output_if_shown(sid);
        }
        // Upload/import frames BEFORE `poll_providers` so failed GPU imports cancel their pending
        // commit/ack before `WmState` observes them.
        let _pixels_uploaded = self.upload_provider_pixels();
        let (mut providers_damaged, mut polled_term_news) = self.poll_providers_with_news(dt);
        let fleet_spawn_dirty = self.drain_fleet_spawn_events();
        let repo_loads_dirty = self.drain_pending_repo_loads();
        self.drain_wm_effects();
        let (terminals_dirty, attached_any) = self.sync_terminals_with_attached();
        if attached_any {
            // Pump any newly-attached session on the same tick so pre-attach `has_news` is
            // cleared (no missed wake) and the first drawn frame shows its live screen.
            let (attached_damaged, attached_news) = self.poll_providers_with_news(0.0);
            providers_damaged |= attached_damaged;
            polled_term_news.extend(attached_news);
            self.drain_wm_effects();
        }

        let non_anim_dirty = clipboard_reads_dirty
            || fleet_dirty
            || fleet_spawn_dirty
            || repo_loads_dirty
            || watchers_dirty
            || terminals_dirty
            || ctrl_mutated
            || self.screens.any_active_or_due_redraw_at(now);

        // When an animation is already paced for a future display-refresh deadline and this
        // `about_to_wait` is solely the immediate post-`RedrawRequested` tail with no new input
        // or provider activity, sleep until `next_anim_frame_at` instead of busy-spinning.
        let defer_paced_anim = self.next_anim_frame_at.is_some_and(|due| now < due)
            && !non_anim_dirty
            && self.deferred_live_effects.is_empty();

        let (
            live_phase_dirty,
            atlas_pending,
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
                now.saturating_duration_since(self.last_anim_tick)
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

            // A glyph atlas that ran out of room is rebuilt at the start of a frame once due
            // and allowed; while waiting on `ATLAS_REBUILD_MIN_INTERVAL` or
            // `ATLAS_REBUILD_UNDER_SCENE_EVERY`, `atlas_rebuild_deadline` sleeps cleanly via
            // `ControlFlow::WaitUntil` instead of spinning. Once due, frames are requested until
            // the rebuild runs (bounded by `ATLAS_TICKS_WITHOUT_FRAME` when all outputs are
            // occluded or 0x0).
            let atlas_pending = self.atlas_rebuild_wants_frames(now);
            let animating = self.step_animations(anim_dt) || atlas_pending;
            let offscreen_rendered = self.render_offscreen_providers(now);
            // Flush immediate outbox commands and any already-completed GPU buffer releases.
            self.flush_provider_outboxes();
            self.flush_completed_gpu_releases();

            let mut animating_provider_outputs = Vec::new();
            for (&sid, provider) in &self.providers {
                if provider.is_animating() {
                    if let Some(out_id) = self.shown_output_of_surface(sid) {
                        if self.screens.is_output_renderable(out_id)
                            && !animating_provider_outputs.contains(&out_id)
                        {
                            animating_provider_outputs.push(out_id);
                        }
                    }
                }
            }
            let any_provider_animating = !animating_provider_outputs.is_empty();
            for out_id in animating_provider_outputs {
                self.screens.mark_redraw_unpaced(out_id);
            }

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
                atlas_pending,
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

        // Only genuine global dirt marks every output. Provider commits, metadata updates,
        // pixel uploads, offscreen renders, provider animations, and per-output camera/window
        // animations have already marked their exact owning output(s) above.
        let global_anim_redraw =
            !defer_paced_anim && (atlas_pending || self.live_wants_tick() || kill_arm_active);
        let global_event_redraw = if defer_paced_anim {
            kill_expired
        } else {
            clipboard_reads_dirty
                || fleet_dirty
                || fleet_spawn_dirty
                || watchers_dirty
                || terminals_dirty
                || live_phase_dirty
                || kill_expired
        };
        if global_anim_redraw {
            self.screens.mark_redraw_all_unpaced();
        } else if global_event_redraw {
            self.screens.mark_redraw_all();
        }
        let global_redraw_needed = global_anim_redraw || global_event_redraw;
        if !polled_term_news.is_empty() {
            self.grant_shown_terminals_without_present(&polled_term_news);
        }
        let released_gated = self.screens.release_due_redraws(now);
        let gated_now = self.screens.take_gated_redraws();
        if gated_now > 0 {
            self.metrics.record_gated_redraws(gated_now);
        }

        let any_redraw_scheduled = global_redraw_needed
            || released_gated
            || self.screens.any_needs_redraw()
            || providers_damaged
            || offscreen_rendered
            || repo_loads_dirty;
        let only_readonly_control = ctrl_handled
            && !ctrl_mutated
            && !had_window_event
            && !any_redraw_scheduled
            && !autosave_ran;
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
        let wait_deadline = [
            self.autosave.next_deadline(),
            kill_arm_deadline,
            self.atlas_rebuild_deadline(now),
            self.screens.next_gated_redraw_deadline(),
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
        (flow, should_exit)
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

    fn two_output_app(dir: &Path) -> (StageApp, OutputId, WorkspaceId, OutputId, WorkspaceId) {
        let mut app = crate::app::control::tests::test_app(dir);
        // Disable spawn/camera animations so layout settles immediately on the settle tick
        // without needing multi-frame easing.
        app.live_config.anim.enabled = false;
        let out_a = *app.wm.outputs.keys().next().expect("output A");
        let ws_a1 = app.wm.outputs[&out_a].active_workspace;
        let (out_b, ws_b1) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
        app.install_output_hud_layers(out_a);
        app.install_output_hud_layers(out_b);
        app.screens.register_test_output(out_a, (1280, 800));
        app.screens.register_test_output(out_b, (1280, 800));
        app.drain_wm_effects();
        (app, out_a, ws_a1, out_b, ws_b1)
    }

    fn open_waiting_terminal_on(
        app: &mut StageApp,
        ws: WorkspaceId,
        id: &str,
        title: &str,
        split: SplitPlacement,
        focus: bool,
    ) -> (WindowId, SurfaceId) {
        let sid = app.alloc_surface_id();
        let target = app.terms.local.clone();
        let mut provider = TerminalProvider::waiting(
            sid,
            target,
            id.to_owned(),
            Some(title.to_owned()),
            "ready",
            crate::providers::terminal::DEFAULT_CELL_SIZE,
        );
        provider.set_home_namespace(true);
        app.register_provider_window_split(
            HostProvider::Terminal(Box::new(provider)),
            Some(ws),
            split,
            focus,
        )
        .expect("open terminal window")
    }

    fn settle_and_clear_redraws(app: &mut StageApp, out_a: OutputId, out_b: OutputId, t: Instant) {
        app.drain_wm_effects();
        let _ = app.tick_frame(t);
        let _ = app.tick_frame(t + Duration::from_millis(1));
        app.screens.clear_redraw(out_a);
        app.screens.clear_redraw(out_b);
    }

    #[test]
    fn per_output_terminal_commit_damages_only_owning_output_and_hidden_commits_damage_none() {
        let dir = crate::app::control::tests::private_dir("per-output-damage");
        let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);
        let ws_a2 = app
            .wm
            .create_workspace(out_a, "ws-a2")
            .expect("second workspace on output A");

        // Visible terminal + stacked sibling turned into tabbed column on Output A (WS A1).
        let (win_a_vis, sid_a_vis) = open_waiting_terminal_on(
            &mut app,
            ws_a1,
            "term-a-vis",
            "a-vis",
            SplitPlacement::Default,
            true,
        );
        let (win_a_tab, sid_a_tab) = open_waiting_terminal_on(
            &mut app,
            ws_a1,
            "term-a-tab",
            "a-tab",
            SplitPlacement::Horizontal,
            false,
        );
        // Make the column tabbed with `win_a_vis` active and `win_a_tab` an inactive tab.
        app.wm.dispatch(WmAction::FocusWindow(win_a_vis));
        app.wm.dispatch(WmAction::ToggleTabbed);
        assert!(
            app.wm.window_shown(win_a_vis) && !app.wm.window_shown(win_a_tab),
            "win_a_vis must be shown and win_a_tab must be hidden behind the active tab"
        );

        // Hidden terminal on inactive workspace WS A2 of Output A.
        let (win_a_hidden_ws, sid_a_hidden_ws) = open_waiting_terminal_on(
            &mut app,
            ws_a2,
            "term-a-ws2",
            "a-ws2",
            SplitPlacement::Default,
            false,
        );
        assert!(!app.wm.window_shown(win_a_hidden_ws));

        // Visible terminal on Output B (WS B1).
        let (win_b_vis, sid_b_vis) = open_waiting_terminal_on(
            &mut app,
            ws_b1,
            "term-b-vis",
            "b-vis",
            SplitPlacement::Default,
            false,
        );
        assert!(app.wm.window_shown(win_b_vis));

        let t0 = Instant::now();
        settle_and_clear_redraws(&mut app, out_a, out_b, t0);
        assert!(!app.screens.needs_redraw(out_a) && !app.screens.needs_redraw(out_b));

        // 1. Content commit on Output A's visible terminal marks ONLY Output A dirty.
        let req_a0 = app.screens.redraw_requests(out_a);
        let req_b0 = app.screens.redraw_requests(out_b);
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
            t.wait("frame-1");
        }
        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(5));
        assert_eq!(
            flow,
            ControlFlow::Wait,
            "terminal commit must stay idle 0Hz"
        );
        assert!(
            app.screens.needs_redraw(out_a),
            "Output A must be marked dirty for its visible terminal commit"
        );
        assert_eq!(app.screens.redraw_requests(out_a), req_a0 + 1);
        assert!(
            !app.screens.needs_redraw(out_b),
            "Output B must stay clean when only Output A's terminal commits"
        );
        assert_eq!(app.screens.redraw_requests(out_b), req_b0);
        app.screens.clear_redraw(out_a);

        // 2. Content commit on inactive-workspace terminal marks ZERO outputs dirty.
        let req_a1 = app.screens.redraw_requests(out_a);
        let req_b1 = app.screens.redraw_requests(out_b);
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_hidden_ws) {
            t.wait("ws2-output");
        }
        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(10));
        assert_eq!(flow, ControlFlow::Wait);
        assert!(
            !app.screens.needs_redraw(out_a),
            "inactive-workspace terminal commit must not wake Output A"
        );
        assert!(
            !app.screens.needs_redraw(out_b),
            "inactive-workspace terminal commit must not wake Output B"
        );
        assert_eq!(app.screens.redraw_requests(out_a), req_a1);
        assert_eq!(app.screens.redraw_requests(out_b), req_b1);

        // 3. Content commit on inactive-tab terminal marks ZERO outputs dirty.
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_tab) {
            t.wait("inactive-tab-output");
        }
        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(15));
        assert_eq!(flow, ControlFlow::Wait);
        assert!(
            !app.screens.needs_redraw(out_a),
            "inactive-tab terminal commit must not wake Output A"
        );
        assert!(
            !app.screens.needs_redraw(out_b),
            "inactive-tab terminal commit must not wake Output B"
        );
        assert_eq!(app.screens.redraw_requests(out_a), req_a1);
        assert_eq!(app.screens.redraw_requests(out_b), req_b1);

        // 4. Content commit on Output B's visible terminal marks ONLY Output B dirty.
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_b_vis) {
            t.wait("out-b-frame");
        }
        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(20));
        assert_eq!(flow, ControlFlow::Wait);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(app.screens.needs_redraw(out_b));
        assert_eq!(app.screens.redraw_requests(out_a), req_a1);
        assert_eq!(app.screens.redraw_requests(out_b), req_b1 + 1);
    }

    #[test]
    fn update_meta_marks_only_outputs_displaying_title_or_urgency() {
        use crate::providers::WaylandSurfaceProvider;
        use glyph_wayland::{ClientId, SurfaceKey, WaylandEvent};

        let dir = crate::app::control::tests::private_dir("update-meta-per-output");
        let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);
        let ws_a2 = app
            .wm
            .create_workspace(out_a, "ws-a2")
            .expect("second workspace on A");

        // Tabbed column on Output A: active tab + inactive sibling tab.
        let (win_a_vis, sid_a_vis) = open_waiting_terminal_on(
            &mut app,
            ws_a1,
            "term-a-vis",
            "alpha",
            SplitPlacement::Default,
            true,
        );
        let (win_a_tab, sid_a_tab) = open_waiting_terminal_on(
            &mut app,
            ws_a1,
            "term-a-tab",
            "beta",
            SplitPlacement::Horizontal,
            false,
        );
        app.wm.dispatch(WmAction::FocusWindow(win_a_vis));
        app.wm.dispatch(WmAction::ToggleTabbed);

        // Unlisted terminal on Output A's inactive workspace WS A2.
        let (_win_a_ws2, sid_a_ws2) = open_waiting_terminal_on(
            &mut app,
            ws_a2,
            "term-a-ws2",
            "ws2",
            SplitPlacement::Default,
            false,
        );

        // Non-terminal (Wayland) window on Output A (WS A1).
        let wl_sid = app.alloc_surface_id();
        let wl_key = SurfaceKey {
            client: ClientId(9),
            object_id: 1,
        };
        let wl_provider = WaylandSurfaceProvider::new(
            wl_sid,
            wl_key,
            99,
            "Browser".into(),
            "browser".into(),
            Instant::now(),
        );
        let (_wl_win, _) = app
            .register_provider_window_split(
                HostProvider::Wayland(Box::new(wl_provider)),
                Some(ws_a1),
                SplitPlacement::Default,
                false,
            )
            .expect("wayland window on A");

        // Focused terminal on Output B.
        let (win_b_foc, sid_b_foc) = open_waiting_terminal_on(
            &mut app,
            ws_b1,
            "term-b-foc",
            "b-shell",
            SplitPlacement::Default,
            true,
        );
        assert_eq!(app.wm.seat.keyboard_focus, Some(win_b_foc));
        assert!(app.wm.window_shown(win_a_vis) && !app.wm.window_shown(win_a_tab));

        let mut now = Instant::now();
        settle_and_clear_redraws(&mut app, out_a, out_b, now);

        // === Case 1: Dock collapsed (no dock footer or lists on either output) ===
        app.dock.toggle_collapsed();
        assert!(app.dock.config().collapsed);
        app.sync_dock_layers_all();
        now += Duration::from_millis(5);
        settle_and_clear_redraws(&mut app, out_a, out_b, now);

        // 1a. Unfocused visible terminal on A changes title -> ONLY Output A redraws.
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
            t.push_meta_update_for_test(Some("alpha-2".into()), None);
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(app.screens.needs_redraw(out_a));
        assert!(
            !app.screens.needs_redraw(out_b),
            "collapsed dock on B must not wake for A's title change"
        );
        app.screens.clear_redraw(out_a);

        // 1b. Inactive-workspace terminal on A changes title -> ZERO outputs redraw.
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_ws2) {
            t.push_meta_update_for_test(Some("ws2-renamed".into()), None);
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.screens.needs_redraw(out_b));

        // 1c. Inactive tab sibling on A changes title -> Output A DOES redraw (active tab's
        //     titlebar tab-strip displays sibling titles!), Output B stays clean.
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_tab) {
            t.push_meta_update_for_test(Some("beta-2".into()), None);
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(
            app.screens.needs_redraw(out_a),
            "active tab strip on A must redraw when an inactive sibling tab renames"
        );
        assert!(!app.screens.needs_redraw(out_b));
        app.screens.clear_redraw(out_a);

        // 1d. Focused terminal on B changes title while dock collapsed -> ONLY Output B redraws.
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_b_foc) {
            t.push_meta_update_for_test(Some("b-shell-2".into()), None);
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(app.screens.needs_redraw(out_b));
        app.screens.clear_redraw(out_b);

        // === Case 2: Dock expanded on Workspace tab ===
        app.dock.toggle_collapsed();
        assert!(!app.dock.config().collapsed);
        app.sync_dock_layers_all();
        now += Duration::from_millis(5);
        settle_and_clear_redraws(&mut app, out_a, out_b, now);

        // 2a. Focused terminal on B changes title -> BOTH A and B redraw (expanded dock footer
        //     on every output renders `focused_title`).
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_b_foc) {
            t.push_meta_update_for_test(Some("b-shell-3".into()), None);
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(
            app.screens.needs_redraw(out_a),
            "expanded dock footer on A shows focused window's title"
        );
        assert!(app.screens.needs_redraw(out_b));
        app.screens.clear_redraw(out_a);
        app.screens.clear_redraw(out_b);

        // 2b. Unfocused non-terminal (Wayland) window on A changes title -> ONLY Output A
        //     redraws (`OTHER WINDOWS` lists per-output non-terminal windows only).
        if let Some(HostProvider::Wayland(w)) = app.providers.get_mut(&wl_sid) {
            w.handle_wayland_event(WaylandEvent::ToplevelTitle {
                surface: wl_key,
                title: "Browser — Docs".into(),
            });
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(app.screens.needs_redraw(out_a));
        assert!(
            !app.screens.needs_redraw(out_b),
            "Output B's dock does not list Output A's non-terminal windows"
        );
        app.screens.clear_redraw(out_a);

        // 2c. Unfocused unlisted terminal on A changes title -> BOTH A and B redraw because
        //     cross-output dock `GROUPS` falls back to `win.title` when not in `terms.snapshot`.
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
            t.push_meta_update_for_test(Some("alpha-unlisted".into()), None);
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(app.screens.needs_redraw(out_a));
        assert!(
            app.screens.needs_redraw(out_b),
            "unlisted terminal row in B's expanded GROUPS dock displays win.title"
        );
        app.screens.clear_redraw(out_a);
        app.screens.clear_redraw(out_b);

        // 2d. Once `term-a-vis` IS listed in `terms.snapshot` (the steady-state live case),
        //     its `GROUPS` row renders `TermInfo.label/title`, NOT `win.title`, so an OSC title
        //     change on unfocused `term-a-vis` redraws ONLY Output A (titlebar), NOT Output B!
        let mut snap = term_session::Snapshot {
            version: app.terms.dir.snapshot_version(),
            ..Default::default()
        };
        let listed_info: TermInfo = serde_json::from_value(serde_json::json!({
            "id": "term-a-vis",
            "handle": 1,
            "pid": 42,
            "argv": ["zsh"],
            "cwd": "/tmp",
            "cols": 80,
            "rows": 24,
            "title": "listed-title",
            "label": "",
            "alt": false,
            "seq": 0,
            "created_at": 0,
            "subscribers": { "own": 1, "attach": 0, "watch": 0 }
        }))
        .expect("TermInfo JSON");
        snap.namespaces.insert(
            app.terms.local.clone(),
            term_session::NsState::Live(vec![listed_info]),
        );
        app.terms.set_snapshot_for_test(snap);
        // Keep `sync_terminals` quiet on the waiting test providers during this check.
        for &sid in &[sid_a_vis, sid_a_tab, sid_a_ws2, sid_b_foc] {
            app.terms.pending_agent_spawns.insert(sid);
        }
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
            t.push_meta_update_for_test(Some("alpha-listed-osc".into()), None);
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(app.screens.needs_redraw(out_a));
        assert!(
            !app.screens.needs_redraw(out_b),
            "listed unfocused terminal OSC title does not change B's dock GROUPS row"
        );
        app.screens.clear_redraw(out_a);

        // 2e. Urgent flag change on unfocused terminal on A -> BOTH A and B redraw (`GROUPS`
        //     highlights `window.urgent` on expanded Workspace docks).
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
            t.push_meta_update_for_test(None, Some(true));
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(app.screens.needs_redraw(out_a));
        assert!(
            app.screens.needs_redraw(out_b),
            "expanded GROUPS dock on B renders terminal urgency border"
        );
        app.screens.clear_redraw(out_a);
        app.screens.clear_redraw(out_b);

        // 2f. Collapse the terminal's machine section in dock -> urgent toggle on A redraws
        //     ONLY Output A (titlebar / minimap / A's workspace pill), leaving B clean.
        let term_host = match &app.terms.local {
            term_session::Target::BusStream { host, .. } => host.clone(),
            _ => app
                .local_host_name()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "local".to_owned()),
        };
        app.dock.toggle_machine_collapsed(&term_host);
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
            t.push_meta_update_for_test(None, Some(false));
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(app.screens.needs_redraw(out_a));
        assert!(
            !app.screens.needs_redraw(out_b),
            "folded machine in B's GROUPS dock hides terminal urgency row"
        );
        app.screens.clear_redraw(out_a);
        app.dock.toggle_machine_collapsed(&term_host);

        // 2g. Switch dock to `Apps` tab -> unfocused terminal urgency no longer appears on B,
        //     but focused terminal title change on B MUST still redraw A for the dock footer.
        app.dock.set_active_tab(DockTab::Apps);
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
            t.push_meta_update_for_test(None, Some(true));
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(app.screens.needs_redraw(out_a));
        assert!(
            !app.screens.needs_redraw(out_b),
            "Apps-tab dock on B does not render GROUPS terminal urgency"
        );
        app.screens.clear_redraw(out_a);

        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_b_foc) {
            t.push_meta_update_for_test(Some("b-shell-apps-footer".into()), None);
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(
            app.screens.needs_redraw(out_a),
            "expanded dock footer on A must still redraw for focused title on Apps tab"
        );
        assert!(app.screens.needs_redraw(out_b));
    }

    #[test]
    fn wayland_frame_request_damages_only_owning_visible_output() {
        use crate::providers::WaylandSurfaceProvider;
        use glyph_wayland::{ClientId, SurfaceKey, WaylandEvent};

        let dir = crate::app::control::tests::private_dir("wl-per-output");
        let (mut app, out_a, ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
        let ws_a2 = app
            .wm
            .create_workspace(out_a, "ws-a2")
            .expect("second workspace on A");

        let sid_vis = app.alloc_surface_id();
        let key_vis = SurfaceKey {
            client: ClientId(1),
            object_id: 10,
        };
        let p_vis = WaylandSurfaceProvider::new(
            sid_vis,
            key_vis,
            101,
            "wl-vis".into(),
            "app".into(),
            Instant::now(),
        );
        app.register_provider_window_split(
            HostProvider::Wayland(Box::new(p_vis)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("visible wayland");

        let sid_hid = app.alloc_surface_id();
        let key_hid = SurfaceKey {
            client: ClientId(1),
            object_id: 11,
        };
        let p_hid = WaylandSurfaceProvider::new(
            sid_hid,
            key_hid,
            102,
            "wl-hid".into(),
            "app".into(),
            Instant::now(),
        );
        app.register_provider_window_split(
            HostProvider::Wayland(Box::new(p_hid)),
            Some(ws_a2),
            SplitPlacement::Default,
            false,
        )
        .expect("hidden wayland");

        let mut now = Instant::now();
        settle_and_clear_redraws(&mut app, out_a, out_b, now);

        // Visible Wayland surface requests a frame -> ONLY Output A marked dirty.
        if let Some(HostProvider::Wayland(w)) = app.providers.get_mut(&sid_vis) {
            w.handle_wayland_event(WaylandEvent::FrameRequested { surface: key_vis });
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(app.screens.needs_redraw(out_a));
        assert!(!app.screens.needs_redraw(out_b));
        app.screens.clear_redraw(out_a);

        // Hidden-workspace Wayland surface requests a frame -> ZERO outputs marked dirty.
        if let Some(HostProvider::Wayland(w)) = app.providers.get_mut(&sid_hid) {
            w.handle_wayland_event(WaylandEvent::FrameRequested { surface: key_hid });
        }
        now += Duration::from_millis(5);
        let _ = app.tick_frame(now);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.screens.needs_redraw(out_b));
    }

    #[test]
    fn early_returns_clear_needs_redraw_and_keep_defer_paced_anim_unpoisoned() {
        let dir = crate::app::control::tests::private_dir("defer-paced-anim");
        let (mut app, out_a, _ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
        let t0 = Instant::now();
        settle_and_clear_redraws(&mut app, out_a, out_b, t0);

        // Simulate an active paced animation whose next frame is due at `t0 + 16ms`,
        // right after Output A finished presenting (`needs_redraw(out_a) == false`).
        let due = t0 + Duration::from_millis(16);
        app.prev_control_flow_poll = true;
        app.next_anim_frame_at = Some(due);
        app.last_anim_tick = t0;

        // 1. Output B receives a non-retrying acquire failure (`Validation`) while marked dirty
        //    -> must enter `acquire_held` and clear `needs_redraw(out_b)` so `defer_paced_anim`
        //    sleeps cleanly to `due`.
        app.screens.mark_redraw(out_b);
        assert!(app.screens.needs_redraw(out_b));
        let rec = app
            .render_output_acquire_failure_for_test(out_b, wgpu::CurrentSurfaceTexture::Validation)
            .expect("renderable output runs forward pass");
        assert!(!rec.reconfigure && !rec.request_redraw);
        assert!(app.screens.is_acquire_held(out_b));
        assert!(!app.screens.any_needs_redraw());

        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(2));
        assert_eq!(flow, ControlFlow::WaitUntil(due));
        assert_eq!(
            app.last_anim_tick, t0,
            "defer_paced_anim must skip animation stepping when no output is dirty"
        );

        // Recover Output B before exercising 0x0 and occlusion preflight clears.
        app.present_output_for_test(out_b);
        assert!(!app.screens.is_acquire_held(out_b));

        // 2. Output B becomes 0x0 while dirty -> preflight clears `needs_redraw(out_b)`.
        app.screens.mark_redraw(out_b);
        app.screens.set_test_inner_size(out_b, (0, 0));
        if let Some(st) = app.screens.draw_state_mut(out_b) {
            st.needs_redraw = true;
        }
        assert_eq!(app.render_output_preflight(out_b), None);
        assert!(!app.screens.any_needs_redraw());

        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(4));
        assert_eq!(flow, ControlFlow::WaitUntil(due));
        assert_eq!(app.last_anim_tick, t0);

        // 3. Output B is occluded while dirty -> preflight clears `needs_redraw(out_b)`.
        app.screens.set_test_inner_size(out_b, (1280, 800));
        app.screens.mark_redraw(out_b);
        app.on_output_occluded(out_b, true);
        assert!(!app.screens.any_needs_redraw());

        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(6));
        assert_eq!(flow, ControlFlow::WaitUntil(due));
        assert_eq!(app.last_anim_tick, t0);
    }

    #[test]
    fn event_driven_frame_pacer_gates_releases_preserves_credits_and_separates_outputs() {
        use crate::providers::terminal::DEFAULT_CELL_SIZE;
        use crate::screens::{frame_pacing_slack, RedrawSchedule};
        use term_cells::Screen;
        use term_session::Role;

        let dir = crate::app::control::tests::private_dir("event-frame-pacer");
        let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);

        let interval_60 = Duration::from_micros(16_667);
        let interval_120 = Duration::from_micros(8_333);
        let slot_offset_60 = interval_60 - frame_pacing_slack(interval_60);
        let slot_offset_120 = interval_120 - frame_pacing_slack(interval_120);

        // Configure out_a as 60 Hz non-Wayland paced output and out_b as Wayland (unpaced) first.
        app.screens.set_test_output_pacing(out_a, true, interval_60);
        app.screens
            .set_test_output_pacing(out_b, false, interval_60);

        // Mount a Mock terminal on out_a to prove credit soundness across deferral & occlusion.
        let sid_a = app.alloc_surface_id();
        let mock_a = TerminalProvider::mock_for_stage_test(
            sid_a,
            app.terms.local.clone(),
            "pacer-mock-a".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        app.register_provider_window_split(
            HostProvider::Terminal(Box::new(mock_a)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register mock terminal on out_a");

        // Mount a Mock terminal on out_b as well for multi-output refresh-rate testing.
        let sid_b = app.alloc_surface_id();
        let mock_b = TerminalProvider::mock_for_stage_test(
            sid_b,
            app.terms.local.clone(),
            "pacer-mock-b".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        app.register_provider_window_split(
            HostProvider::Terminal(Box::new(mock_b)),
            Some(ws_b1),
            SplitPlacement::Default,
            false,
        )
        .expect("register mock terminal on out_b");

        let grants_a = |app: &StageApp| match app.providers.get(&sid_a) {
            Some(HostProvider::Terminal(t)) => t.mock_grants_for_test(),
            _ => panic!("missing mock terminal A"),
        };

        let t0 = Instant::now();
        settle_and_clear_redraws(&mut app, out_a, out_b, t0);

        // 1. Present out_a (acquire at t0) -> event mark at t0 + 5 ms is Gated(slot),
        //    needs_redraw == true, redraw_requests unchanged, gated incremented, and
        //    tick_frame(t0 + 5 ms) returns WaitUntil(slot).
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        let expected_slot = t0 + slot_offset_60;
        assert_eq!(app.screens.next_slot(out_a), Some(expected_slot));
        let req_a0 = app.screens.redraw_requests(out_a);
        let t5 = t0 + Duration::from_millis(5);
        assert_eq!(
            app.screens.mark_redraw_at(out_a, t5),
            RedrawSchedule::Gated(expected_slot)
        );
        assert!(app.screens.needs_redraw(out_a));
        assert!(app.screens.is_redraw_deferred(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_a0);

        let (flow_t5, _) = app.tick_frame(t5);
        assert_eq!(
            flow_t5,
            ControlFlow::WaitUntil(expected_slot),
            "tick_frame while gated must return WaitUntil(slot)"
        );
        assert_eq!(app.screens.redraw_requests(out_a), req_a0);
        let frames_snap = app.metrics.sample_frames(false, false);
        assert_eq!(frames_snap.gated, 1, "gated counter must increment");

        // 2. tick_frame(slot): OS redraw_requests increments by 1 and deferred clears.
        let (flow_slot, _) = app.tick_frame(expected_slot);
        assert_eq!(flow_slot, ControlFlow::Wait);
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_a0 + 1,
            "reaching slot must release exactly one OS redraw"
        );
        assert!(app.screens.needs_redraw(out_a));
        assert!(!app.screens.is_redraw_deferred(out_a));

        // 3. Animation mark at t1 + 5 ms is NOT gated (requests immediately).
        let t1 = expected_slot + Duration::from_millis(1);
        assert!(app.present_output_at_for_test(out_a, t1).is_some());
        let req_a1 = app.screens.redraw_requests(out_a);
        app.screens.mark_redraw_unpaced(out_a);
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_a1 + 1,
            "animation/unpaced mark must bypass the frame gate"
        );
        assert!(!app.screens.is_redraw_deferred(out_a));

        // 4 & 5. Mock terminal with news on a deferred output: grants == 0 while deferred,
        //        grants == 1 after present; and occluding while deferred yields needs_redraw == false,
        //        zero OS redraws, and zero grants!
        let t2 = t1 + Duration::from_millis(20);
        assert!(app.present_output_at_for_test(out_a, t2).is_some());
        let slot2 = t2 + slot_offset_60;
        let req_a2 = app.screens.redraw_requests(out_a);
        let grants_before = grants_a(&app);

        let mut scr_deferred = Screen::new(80, 24);
        scr_deferred.generation = 10;
        scr_deferred.row_mut(0)[0].content = u32::from('A');
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
            t.push_mock_screen_for_test(scr_deferred);
        }
        let (flow_news, _) = app.tick_frame(t2 + Duration::from_millis(5));
        assert_eq!(flow_news, ControlFlow::WaitUntil(slot2));
        assert!(app.screens.needs_redraw(out_a));
        assert!(app.screens.is_redraw_deferred(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_a2);
        assert_eq!(
            grants_a(&app),
            grants_before,
            "deferred output must hold terminal credits at 0 until present"
        );

        // Release at slot2 and present -> grants increments by exactly 1.
        let _ = app.tick_frame(slot2);
        assert_eq!(app.screens.redraw_requests(out_a), req_a2 + 1);
        assert_eq!(
            grants_a(&app),
            grants_before,
            "releasing redraw request still waits for actual present before granting"
        );
        assert!(app.present_output_at_for_test(out_a, slot2).is_some());
        assert_eq!(
            grants_a(&app),
            grants_before + 1,
            "present must grant exactly 1 credit to drawn mock terminal"
        );

        // Scenario 4: Occlude while deferred -> needs_redraw == false, 0 OS redraws, 0 grants.
        let t3 = slot2 + Duration::from_millis(20);
        assert!(app.present_output_at_for_test(out_a, t3).is_some());
        let req_a3 = app.screens.redraw_requests(out_a);
        let grants_pre_occ = grants_a(&app);
        let mut scr_occ = Screen::new(80, 24);
        scr_occ.generation = 11;
        scr_occ.row_mut(0)[0].content = u32::from('B');
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
            t.push_mock_screen_for_test(scr_occ);
        }
        let _ = app.tick_frame(t3 + Duration::from_millis(5));
        assert!(app.screens.needs_redraw(out_a) && app.screens.is_redraw_deferred(out_a));
        app.on_output_occluded(out_a, true);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.screens.is_redraw_deferred(out_a));
        let (flow_occ, _) = app.tick_frame(t3 + Duration::from_millis(30));
        assert_eq!(flow_occ, ControlFlow::Wait);
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_a3,
            "occluded deferred output must issue 0 OS redraws"
        );
        assert_eq!(
            grants_a(&app),
            grants_pre_occ,
            "occluded deferred output must issue 0 terminal grants"
        );
        // Un-occlude for scenario 7.
        app.on_output_occluded(out_a, false);
        app.screens.clear_redraw(out_a);

        // 6. Compositor-paced (Wayland) output out_b: event mark at t4 + 5 ms is NOT gated.
        let t4 = t3 + Duration::from_millis(40);
        assert!(app.present_output_at_for_test(out_b, t4).is_some());
        let req_b0 = app.screens.redraw_requests(out_b);
        assert_eq!(
            app.screens
                .mark_redraw_at(out_b, t4 + Duration::from_millis(5)),
            RedrawSchedule::Request,
            "compositor-paced (Wayland) output must NOT be gated"
        );
        assert_eq!(app.screens.redraw_requests(out_b), req_b0 + 1);
        app.screens.clear_redraw(out_b);

        // 7. Multi-output with different refresh intervals (out_a = 60 Hz, out_b = 120 Hz):
        //    each output gates at its own cached interval, and min_frame_interval() uses 120 Hz.
        app.screens.set_test_output_pacing(out_a, true, interval_60);
        app.screens
            .set_test_output_pacing(out_b, true, interval_120);
        assert_eq!(app.screens.min_frame_interval(), interval_120);

        let t5_multi = t4 + Duration::from_millis(30);
        assert!(app.present_output_at_for_test(out_a, t5_multi).is_some());
        assert!(app.present_output_at_for_test(out_b, t5_multi).is_some());
        let slot_a = t5_multi + slot_offset_60;
        let slot_b = t5_multi + slot_offset_120;
        assert!(slot_b < slot_a);

        let req_a_m = app.screens.redraw_requests(out_a);
        let req_b_m = app.screens.redraw_requests(out_b);
        assert_eq!(
            app.screens
                .mark_redraw_at(out_a, t5_multi + Duration::from_millis(5)),
            RedrawSchedule::Gated(slot_a)
        );
        assert_eq!(
            app.screens
                .mark_redraw_at(out_b, t5_multi + Duration::from_millis(5)),
            RedrawSchedule::Gated(slot_b)
        );

        // At t5_multi + 5 ms, WaitUntil picks the earliest slot (120 Hz out_b).
        let (flow_m0, _) = app.tick_frame(t5_multi + Duration::from_millis(5));
        assert_eq!(flow_m0, ControlFlow::WaitUntil(slot_b));
        assert_eq!(app.screens.redraw_requests(out_a), req_a_m);
        assert_eq!(app.screens.redraw_requests(out_b), req_b_m);

        // At slot_b (~7.5 ms), ONLY 120 Hz out_b releases; 60 Hz out_a stays gated until slot_a!
        let (flow_m1, _) = app.tick_frame(slot_b);
        assert_eq!(flow_m1, ControlFlow::WaitUntil(slot_a));
        assert_eq!(app.screens.redraw_requests(out_b), req_b_m + 1);
        assert_eq!(app.screens.redraw_requests(out_a), req_a_m);

        // At slot_a (~15.7 ms), 60 Hz out_a releases too!
        let (flow_m2, _) = app.tick_frame(slot_a);
        assert_eq!(flow_m2, ControlFlow::Wait);
        assert_eq!(app.screens.redraw_requests(out_a), req_a_m + 1);
        assert_eq!(app.screens.redraw_requests(out_b), req_b_m + 1);
    }

    #[test]
    fn pending_terminal_latencies_clear_on_occlusion_zero_size_and_workspace_hide() {
        use crate::providers::terminal::DEFAULT_CELL_SIZE;
        use glyph_port::{Modifiers, SurfaceInput};
        use term_cells::Screen;
        use term_session::Role;

        let dir = crate::app::control::tests::private_dir("hide-clears-latencies");
        let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);
        let ws_a2 = app
            .wm
            .create_workspace(out_a, "ws-a2")
            .expect("second workspace on out_a");

        let interval_60 = Duration::from_micros(16_667);
        app.screens.set_test_output_pacing(out_a, true, interval_60);
        app.screens
            .set_test_output_pacing(out_b, false, interval_60);

        let sid_a = app.alloc_surface_id();
        let mock_a = TerminalProvider::mock_for_stage_test(
            sid_a,
            app.terms.local.clone(),
            "lat-mock-a".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        app.register_provider_window_split(
            HostProvider::Terminal(Box::new(mock_a)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register mock terminal A");

        let sid_b = app.alloc_surface_id();
        let mock_b = TerminalProvider::mock_for_stage_test(
            sid_b,
            app.terms.local.clone(),
            "lat-mock-b".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        app.register_provider_window_split(
            HostProvider::Terminal(Box::new(mock_b)),
            Some(ws_b1),
            SplitPlacement::Default,
            false,
        )
        .expect("register mock terminal B");

        let mut next_gen = 100u64;
        let mut send_key_and_commit =
            |app: &mut StageApp, sid: SurfaceId, ch: char, now: Instant| {
                next_gen += 1;
                let key_input = SurfaceInput::Key {
                    key: ch.to_string(),
                    code: Some("KeyA".to_owned()),
                    text: Some(ch.to_string()),
                    pressed: true,
                    repeat: false,
                    mods: Modifiers::default(),
                };
                app.route_surface_events(vec![(sid, key_input)]);
                let mut scr = Screen::new(80, 24);
                scr.generation = next_gen;
                scr.row_mut(0)[0].content = u32::from(ch);
                if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
                    t.push_mock_screen_for_test(scr);
                }
                let _ = app.tick_frame(now);
            };

        let mut t = Instant::now();
        settle_and_clear_redraws(&mut app, out_a, out_b, t);

        // Positive control: commit on gated out_a that presents without hiding records 1 sample
        // for both `key_to_present` and `cells_to_present`.
        assert!(app.present_output_at_for_test(out_a, t).is_some());
        t += Duration::from_millis(5);
        send_key_and_commit(&mut app, sid_a, 'a', t);
        assert!(app.screens.is_redraw_deferred(out_a));
        t += Duration::from_millis(20);
        let _ = app.tick_frame(t);
        assert!(app.present_output_at_for_test(out_a, t).is_some());
        let snap0 = app.metrics.sample_frames(false, false);
        assert_eq!(snap0.key_to_present.sample_count, 1);
        assert_eq!(snap0.cells_to_present.sample_count, 1);

        // 1. Occlusion before present: gated commit on out_a + live commit on out_b.
        //    Occluding out_a clears out_a's latencies (0 recorded on reveal) while leaving out_b
        //    untouched (1 recorded on out_b present).
        t += Duration::from_millis(5);
        send_key_and_commit(&mut app, sid_a, 'b', t);
        send_key_and_commit(&mut app, sid_b, 'z', t);
        assert!(app.screens.is_redraw_deferred(out_a));
        app.on_output_occluded(out_a, true);
        app.on_output_occluded(out_a, false);
        t += Duration::from_millis(20);
        assert!(app.present_output_at_for_test(out_a, t).is_some());
        let snap1 = app.metrics.sample_frames(false, false);
        assert_eq!(
            snap1.key_to_present.sample_count, 1,
            "commit followed by occlusion before present must not record key_to_present on reveal"
        );
        assert_eq!(
            snap1.cells_to_present.sample_count, 1,
            "commit followed by occlusion before present must not record cells_to_present on reveal"
        );
        assert!(app.present_output_at_for_test(out_b, t).is_some());
        let snap1b = app.metrics.sample_frames(false, false);
        assert_eq!(
            snap1b.key_to_present.sample_count, 2,
            "occluding out_a must not clear unrelated out_b latencies"
        );
        assert_eq!(snap1b.cells_to_present.sample_count, 2);

        // 2. Resize to `0x0` before present: gated commit on out_a cleared on 0x0 resize so
        //    restoring non-zero size and presenting records 0 samples.
        t += Duration::from_millis(5);
        send_key_and_commit(&mut app, sid_a, 'c', t);
        assert!(app.screens.is_redraw_deferred(out_a));
        app.on_output_resized_for_test(out_a, (0, 0), None);
        app.on_output_resized_for_test(out_a, (1280, 800), None);
        t += Duration::from_millis(20);
        assert!(app.present_output_at_for_test(out_a, t).is_some());
        let snap2 = app.metrics.sample_frames(false, false);
        assert_eq!(
            snap2.key_to_present.sample_count, 2,
            "commit followed by 0x0 resize before present must not record key_to_present on restore"
        );
        assert_eq!(
            snap2.cells_to_present.sample_count, 2,
            "commit followed by 0x0 resize before present must not record cells_to_present on restore"
        );

        // 3. Workspace switch (hiding ws_a1) before present: switching ws_a1 -> ws_a2 clears
        //    ws_a1's terminal latencies so switching back and presenting records 0 samples.
        t += Duration::from_millis(5);
        send_key_and_commit(&mut app, sid_a, 'd', t);
        assert!(app.screens.is_redraw_deferred(out_a));
        app.wm.dispatch(WmAction::SwitchWorkspace(ws_a2));
        app.drain_wm_effects();
        app.wm.dispatch(WmAction::SwitchWorkspace(ws_a1));
        app.drain_wm_effects();
        t += Duration::from_millis(20);
        assert!(app.present_output_at_for_test(out_a, t).is_some());
        let snap3 = app.metrics.sample_frames(false, false);
        assert_eq!(
            snap3.key_to_present.sample_count, 2,
            "commit followed by workspace hide before present must not record key_to_present on reveal"
        );
        assert_eq!(
            snap3.cells_to_present.sample_count, 2,
            "commit followed by workspace hide before present must not record cells_to_present on reveal"
        );

        // 4. Fresh key + commit AFTER reveal records cleanly again.
        t += Duration::from_millis(5);
        send_key_and_commit(&mut app, sid_a, 'e', t);
        t += Duration::from_millis(20);
        let _ = app.tick_frame(t);
        assert!(app.present_output_at_for_test(out_a, t).is_some());
        let snap4 = app.metrics.sample_frames(false, false);
        assert_eq!(snap4.key_to_present.sample_count, 3);
        assert_eq!(snap4.cells_to_present.sample_count, 3);
    }
}
