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

    /// Convert a display refresh interval into a clamped Protocol `1.15` token-bucket rate
    /// (`1..=1000` Hz, defaulting to `60` Hz for zero/non-finite intervals).
    pub(super) fn pace_hz_for_interval(refresh_interval: Duration) -> u16 {
        let secs = refresh_interval.as_secs_f64();
        if !secs.is_finite() || secs <= 0.0 {
            return term_session::DEFAULT_PACE_HZ;
        }
        (1.0 / secs).round().clamp(
            f64::from(term_session::MIN_PACE_HZ),
            f64::from(term_session::MAX_PACE_HZ),
        ) as u16
    }

    /// Protocol `1.15` cell-pacing rate (`1..=1000` Hz) for `output_id`.
    pub(super) fn output_pace_hz(&self, output_id: OutputId) -> u16 {
        Self::pace_hz_for_interval(self.screens.output_refresh_interval(output_id))
    }

    /// Initial or target Protocol `1.15` cell-pacing rate (`1..=1000` Hz) for `surface`,
    /// resolved from its owning output (falling back to the active output or `DEFAULT_PACE_HZ`).
    pub(super) fn pace_hz_for_surface(&self, surface: SurfaceId) -> u16 {
        let out_id = self
            .wm
            .surface_window
            .get(&surface)
            .copied()
            .and_then(|wid| self.output_of_window(wid))
            .or(self.wm.seat.active_output);
        out_id.map_or(term_session::DEFAULT_PACE_HZ, |o| self.output_pace_hz(o))
    }

    /// Single-pass idempotent reconciliation of every provider's per-output state:
    /// visibility (`CompositorMessage::Visibility`), presentation cadence
    /// (`SurfaceProvider::set_target_pace_hz`), and owning output's display DPI scale factor
    /// (`SurfaceProvider::set_scale_factor`).
    ///
    /// - Hidden windows (inactive workspace/tab) and windows on occluded, `0x0`, or acquire-held
    ///   outputs converge every provider (including `Scene3D`, `Terminal`, `RemoteStream`, and
    ///   `RemoteMedia`) to `visible = false` without touching durable ownership or PTY size.
    /// - Each provider receives strictly its OWN hosting output's `pace_hz` and `scale_factor`,
    ///   preventing multi-output DPI clobbering and updating scale immediately when a window moves
    ///   across outputs of different DPIs.
    pub(super) fn sync_provider_output_state(&mut self) {
        let output_ids: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
        let output_states: Vec<(OutputId, bool, u16, f32)> = output_ids
            .into_iter()
            .map(|out_id| {
                let renderable = self.screens.is_output_renderable(out_id);
                let pace_hz =
                    Self::pace_hz_for_interval(self.screens.output_refresh_interval(out_id));
                let scale = self
                    .screens
                    .get(out_id)
                    .map(|s| s.scale_factor)
                    .or_else(|| self.wm.outputs.get(&out_id).map(|o| o.scale_factor))
                    .unwrap_or(1.0)
                    .max(0.25);
                (out_id, renderable, pace_hz, scale)
            })
            .collect();

        for (&sid, provider) in &mut self.providers {
            let win_id = self.wm.surface_window.get(&sid).copied();
            let owner_out = win_id
                .and_then(|wid| self.wm.window_workspace.get(&wid))
                .and_then(|ws_id| self.wm.workspaces.get(ws_id))
                .map(|ws| ws.output);
            let out_state = owner_out
                .and_then(|out_id| output_states.iter().find(|(id, ..)| *id == out_id).copied());
            let is_shown = win_id.is_some_and(|wid| self.wm.window_shown(wid));
            let visible = is_shown && out_state.is_some_and(|(_, renderable, ..)| renderable);

            let p = provider.as_provider_mut();
            p.handle_message(CompositorMessage::Visibility {
                surface: sid,
                visible,
            });
            if let Some((_, _, pace_hz, scale)) = out_state {
                p.set_target_pace_hz(pace_hz);
                p.set_scale_factor(scale);
            }
        }
    }

    #[inline]
    pub(super) fn sync_provider_visibility(&mut self) {
        self.sync_provider_output_state();
    }

    #[inline]
    pub(super) fn sync_provider_pace_hz(&mut self) {
        self.sync_provider_output_state();
    }

    /// Drain incoming decoded events (`Connected`, `Hello`, `TileBatch`, `Closed`, 1-slot
    /// latest-wins `RemoteMediaProvider` surfaces, and Profile 3A `RemoteSceneBridge` 3D updates)
    /// **before** `upload_provider_pixels()` so the final frame before `0 bps` idle uploads and
    /// renders on the very same tick without stranding.
    pub(super) fn drain_remote_stream_events(&mut self) -> bool {
        let mut any = false;
        let mut sibling_spawns: Vec<(String, crate::media::DeskMonitorSpec)> = Vec::new();
        for provider in self.providers.values_mut() {
            match provider {
                HostProvider::RemoteStream(remote) => any |= remote.drain_client_events(),
                HostProvider::RemoteMedia(media) => {
                    any |= media.drain_mailbox();
                    // Only honor `DeskMonitors` sibling-pane announcements from `desk://` streams
                    // (`D15`), never arbitrary non-desk `media://` streams.
                    let is_desk =
                        media.app_id() == "glyph.desk" || media.label().contains("/stage.desk.");
                    let specs = media.take_pending_monitors();
                    if is_desk && !specs.is_empty() {
                        if let Some(host) = media.remote_host() {
                            let host = host.to_owned();
                            for spec in specs {
                                sibling_spawns.push((host.clone(), spec));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        for (host, spec) in sibling_spawns {
            let expected_label = format!("media:{host}/{}", spec.capability);
            let already_open = self.providers.values().any(|p| {
                matches!(
                    p,
                    HostProvider::RemoteMedia(m) if m.is_open() && m.label() == expected_label
                )
            });
            if already_open {
                continue;
            }
            match self.connect_remote_media_via_data_socket(
                &host,
                &spec.capability,
                Some(spec.label.clone()),
            ) {
                Ok(_) => {
                    any = true;
                }
                Err(err) => {
                    log::warn!(
                        "glyph-host: failed opening sibling monitor '{}' ({host}/{}): {err}",
                        spec.label,
                        spec.capability
                    );
                }
            }
        }
        let mut closed_bridges = Vec::new();
        for (&sid, bridge) in &mut self.remote_scenes {
            if let Some(HostProvider::Scene3D(scene)) = self.providers.get_mut(&sid) {
                if bridge.apply_latest_to_scene(scene).is_some() {
                    any = true;
                }
            }
            if bridge.is_closed() {
                closed_bridges.push(sid);
            }
        }
        for sid in closed_bridges {
            self.remote_scenes.remove(&sid);
        }
        if any {
            self.sync_desk_audio_sessions();
        }
        any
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

    /// Pump and poll EVERY provider (never gating out any session when woken). Returns `true`
    /// when any surface state changed.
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
                    app_id,
                    urgent,
                    constraints,
                } => {
                    if let Some(&win_id) = self.wm.surface_window.get(&surface) {
                        let (title_changed, app_id_changed, urgent_changed, constraints_changed) =
                            if let Some(win) = self.wm.windows.get_mut(&win_id) {
                                let tc = title.as_ref().is_some_and(|t| *t != win.title);
                                let ac = app_id.as_ref().is_some_and(|a| *a != win.app_id);
                                let uc = urgent.is_some_and(|u| u != win.flags.urgent);
                                let cc = constraints.is_some_and(|c| c != win.constraints);
                                if let Some(t) = title {
                                    win.title = t;
                                }
                                if let Some(a) = app_id {
                                    win.app_id = a;
                                }
                                if let Some(u) = urgent {
                                    win.flags.urgent = u;
                                }
                                (tc, ac, uc, cc)
                            } else {
                                (false, false, false, false)
                            };
                        if constraints_changed {
                            if let Some(c) = constraints {
                                self.wm.set_window_constraints(win_id, c);
                            }
                        }
                        if title_changed || app_id_changed || urgent_changed || constraints_changed
                        {
                            any_changed |= self.mark_outputs_for_window_meta(
                                win_id,
                                surface,
                                title_changed || app_id_changed,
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

        let had_unregistered = !unregistered.is_empty();
        for sid in unregistered {
            let win_id = self.wm.surface_window.get(&sid).copied();
            if let Some(win_id) = win_id {
                let kill_target = self.surface_kill_target(win_id, sid);
                let _ = self.kill_arm.cancel_target(&kill_target);
            }
            self.forget_port_surface(sid);
            self.remote_scenes.remove(&sid);
            if let Some(mut provider) = self.providers.remove(&sid) {
                if let HostProvider::Terminal(term) = &provider {
                    let zoom_key = terminals::term_zoom_key(term.target(), term.id());
                    if self.pane_font_sizes.remove(&zoom_key).is_some() {
                        self.mark_state_dirty();
                    }
                }
                provider.flush_outbox(&self.wayland, self.frame_ring.as_ref());
                self.gpu_retirer.extend(provider.take_retired_gpu_tokens());
                if let Some(comp) = self.compositor.as_mut() {
                    provider.unregister_gpu(comp);
                }
            }
            if let Some(win_id) = win_id {
                self.wm.dispatch(WmAction::CloseWindow(win_id));
            }
        }
        if had_unregistered {
            self.sync_desk_audio_sessions();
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
        self.sync_provider_output_state();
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
        self.remote_scenes.remove(&surface);
        let mut closed_remote_media = false;
        if let Some(mut provider) = self.providers.remove(&surface) {
            closed_remote_media = matches!(provider, HostProvider::RemoteMedia(_));
            provider
                .as_provider_mut()
                .handle_message(CompositorMessage::CloseRequested { surface });
            // Deliver the close (and anything queued before it) before dropping.
            provider.flush_outbox(&self.wayland, self.frame_ring.as_ref());
            self.gpu_retirer.extend(provider.take_retired_gpu_tokens());
            if let Some(comp) = self.compositor.as_mut() {
                provider.unregister_gpu(comp);
                comp.forget_window(window);
            }
            self.schedule_pending_gpu_releases();
        } else if let Some(comp) = self.compositor.as_mut() {
            comp.forget_window(window);
        }
        if closed_remote_media {
            // Restore the OS cursor immediately if the closed desktop pane left a hidden or
            // custom remote cursor active on any Stage output (J4b).
            let reset_outputs: Vec<OutputId> = self
                .outputs
                .iter()
                .filter(|(_, out)| out.custom_cursor_hash.is_some() || out.cursor_hidden)
                .map(|(&oid, _)| oid)
                .collect();
            for oid in reset_outputs {
                self.set_output_cursor(oid, winit::window::CursorIcon::Default);
            }
        }
        if let Some(ctrl) = &self.control_server {
            ctrl.broadcast_event(&WmEvent::WindowClosed { window });
        }
        self.sync_desk_audio_sessions();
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

    /// Drain `WmState` effects generated by an in-flight render-time animation step on
    /// `render_output_id`: skips redundant `WmEffect::Damage { output: render_output_id }` since
    /// that output is literally about to draw, while dispatching any other effect normally.
    fn drain_wm_effects_for_render_step(&mut self, render_output_id: OutputId) {
        let effects = coalesce_and_order_wm_effects(self.wm.drain_effects());
        for effect in effects {
            match effect {
                WmEffect::Damage { output } if output == render_output_id => {}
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
                    if output != render_output_id {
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
                    if output != render_output_id {
                        self.screens.mark_redraw(output);
                    }
                }
                WmEffect::Damage { output } => self.screens.mark_redraw(output),
            }
        }
    }

    /// Active empty workspace on `output_id` eligible for the calm empty-viewport boundary cue.
    fn active_empty_workspace_on(&self, output_id: OutputId) -> Option<WorkspaceId> {
        if self.world_field.is_active() {
            return None;
        }
        self.wm.outputs.get(&output_id).and_then(|out| {
            (!out.overview
                && self
                    .wm
                    .workspaces
                    .get(&out.active_workspace)
                    .is_some_and(glyph_wm::Workspace::is_empty))
            .then_some(out.active_workspace)
        })
    }

    /// Whether `output_id`'s empty-viewport boundary cue needs an animation or fade-in step.
    fn empty_cue_needs_step(&self, output_id: OutputId) -> bool {
        let active_empty_ws = self.active_empty_workspace_on(output_id);
        let Some(out_state) = self.outputs.get(&output_id) else {
            return false;
        };
        match active_empty_ws {
            Some(ws_id) => {
                out_state.empty_cue_workspace != Some(ws_id) || out_state.empty_cue_opacity < 1.0
            }
            None => out_state.empty_cue_workspace.is_some() || out_state.empty_cue_opacity > 0.0,
        }
    }

    /// Advance or snap `output_id`'s empty-viewport cue opacity by `dt` (clamped `0..=0.1`).
    /// Returns `(changed, still_animating)`.
    fn step_empty_cue_for_output(
        &mut self,
        output_id: OutputId,
        dt: f32,
        anim_enabled: bool,
    ) -> (bool, bool) {
        const EMPTY_CUE_FADE_RATE: f32 = 10.0;
        const EMPTY_CUE_SNAP: f32 = 0.005;
        let active_empty_ws = self.active_empty_workspace_on(output_id);
        let Some(out_state) = self.outputs.get_mut(&output_id) else {
            return (false, false);
        };
        match active_empty_ws {
            Some(ws_id) => {
                if out_state.empty_cue_workspace != Some(ws_id) {
                    out_state.empty_cue_workspace = Some(ws_id);
                    if anim_enabled {
                        // Start at 0.0 on the entry frame so a stale idle `dt` cannot jump
                        // the fade halfway; subsequent VSync frames ease smoothly up.
                        out_state.empty_cue_opacity = 0.0;
                        (true, true)
                    } else {
                        out_state.empty_cue_opacity = 1.0;
                        (true, false)
                    }
                } else if !anim_enabled {
                    if (out_state.empty_cue_opacity - 1.0).abs() > f32::EPSILON {
                        out_state.empty_cue_opacity = 1.0;
                        (true, false)
                    } else {
                        (false, false)
                    }
                } else if out_state.empty_cue_opacity < 1.0 {
                    let prev = out_state.empty_cue_opacity;
                    let next = prev + (1.0 - prev) * (1.0 - (-EMPTY_CUE_FADE_RATE * dt).exp());
                    if (dt > 0.0 && next == prev) || 1.0 - next <= EMPTY_CUE_SNAP {
                        out_state.empty_cue_opacity = 1.0;
                        (true, false)
                    } else {
                        out_state.empty_cue_opacity = next;
                        (true, true)
                    }
                } else {
                    (false, false)
                }
            }
            None => {
                let changed =
                    out_state.empty_cue_workspace.is_some() || out_state.empty_cue_opacity != 0.0;
                out_state.empty_cue_workspace = None;
                out_state.empty_cue_opacity = 0.0;
                (changed, false)
            }
        }
    }

    /// Whether any single-output modal overlay (`palette`, `settings`, `guide`, `viewer`) hosted
    /// on `output_id` has an active scroll ease.
    fn overlay_scroll_animating_on(&self, output_id: OutputId) -> bool {
        if self.active_overlay_output() != Some(output_id) {
            return false;
        }
        self.palette.is_scroll_animating()
            || self.settings.is_scroll_animating()
            || self.guide.is_scroll_animating()
            || self.viewer.is_scroll_animating()
    }

    /// Whether `output_id` has any per-output animation (workspace view easing, window pose/bounds,
    /// camera lerp, empty-viewport fade, or single-output modal scroll) waiting to step.
    fn output_has_per_output_animation(&self, output_id: OutputId) -> bool {
        if !self.live_config.anim.enabled {
            return false;
        }
        self.wm.has_pending_view_animation(output_id)
            || self
                .animator
                .has_pending_for_output(&self.wm, output_id, self.drag.active_window())
            || self.screens.camera_needs_step(output_id)
            || self.empty_cue_needs_step(output_id)
            || self.overlay_scroll_animating_on(output_id)
    }

    /// Whether any shown provider on `output_id` is currently animating (e.g. 3D Repo scene).
    fn output_has_animating_provider(&self, output_id: OutputId) -> bool {
        self.providers.iter().any(|(&sid, p)| {
            p.is_animating() && self.shown_output_of_surface(sid) == Some(output_id)
        })
    }

    /// Whether `output_id` has any active animation that needs another display-synced frame.
    /// Shared by `tick_frame`, `handle_output_vsync`, and `finish_presented_output`.
    pub(super) fn output_has_pending_animation(&self, output_id: OutputId, now: Instant) -> bool {
        self.output_has_per_output_animation(output_id)
            || (self.live_config.anim.enabled
                && self.output_has_expanded_dock(output_id)
                && self.dock.is_scroll_animating())
            || self.output_has_animating_provider(output_id)
            || self.kill_arm.is_active(now)
            || self.live_wants_tick()
    }

    /// Handle a hardware VSync callback (`HostUserEvent::Vsync`) for `output_id` (macOS 14+
    /// `CADisplayLink`): updates cached `refresh_interval`, checks per-output animation state,
    /// and either requests an immediate `RedrawRequested` (same run-loop turn) or pauses the
    /// display link when clean & idle.
    pub(super) fn handle_output_vsync(
        &mut self,
        output_id: OutputId,
        timestamp: f64,
        duration: f64,
    ) -> bool {
        self.handle_output_vsync_at(output_id, timestamp, duration, Instant::now())
    }

    pub(super) fn handle_output_vsync_at(
        &mut self,
        output_id: OutputId,
        timestamp: f64,
        duration: f64,
        now: Instant,
    ) -> bool {
        let prev_interval = self.screens.output_refresh_interval(output_id);
        self.sync_output_camera_target(output_id);
        let output_animating = self.output_has_pending_animation(output_id, now);
        let requested =
            self.screens
                .on_output_vsync(output_id, timestamp, duration, output_animating);
        if self.screens.output_refresh_interval(output_id) != prev_interval {
            self.sync_provider_output_state();
        }
        requested
    }

    /// Render-time animation step executed right before `render_output(output_id)` draws a frame.
    ///
    /// - Advances per-output animations (`wm.tick_output`, `animator.sync_and_step_output`,
    ///   `screens.step_camera_without_redraw`, `empty_cue`, and active overlay scroll) using ONLY
    ///   `output_id`'s monotonic `last_anim_step` (real VSync-to-VSync `dt`, never `AboutToWait`
    ///   `dt ≈ 1 ms`), leaving sibling outputs completely untouched.
    /// - Guards shared multi-output `dock` scroll with monotonic `self.last_global_anim_step` so
    ///   mixed-rate outputs (e.g. 60 Hz + 240 Hz) never double-step shared scroll state.
    pub(super) fn step_animations_for_output(&mut self, output_id: OutputId, now: Instant) {
        let anim_enabled = self.live_config.anim.enabled;
        if !anim_enabled {
            if self.wm.snap_views() {
                self.drain_wm_effects_for_render_step(output_id);
            }
            self.animator.snap_output(&self.wm, output_id);
            self.sync_output_camera_target(output_id);
            let _ = self.screens.snap_camera_without_redraw(output_id);
            let _ = self.step_empty_cue_for_output(output_id, 0.0, false);
            if self.active_overlay_output() == Some(output_id) {
                if self.palette.is_open() {
                    let _ = self.palette.snap_scroll();
                }
                if self.settings.is_open() {
                    let _ = self.settings.snap_scroll();
                }
                if self.guide.is_open() {
                    let _ = self.guide.snap_scroll();
                }
                if self.viewer.is_open() {
                    let _ = self.viewer.snap_scroll();
                }
            }
            let _ = self.dock.snap_scroll();
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
            self.last_global_anim_step = None;
            return;
        }

        // Refresh `target_camera` before checking whether `output_id` has pending animation work.
        self.sync_output_camera_target(output_id);
        let refresh_dt = self
            .screens
            .output_refresh_interval(output_id)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        let has_per_out = self.output_has_per_output_animation(output_id);
        let output_dt = if has_per_out {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                match out.last_anim_step {
                    Some(prev) if now >= prev => {
                        out.last_anim_step = Some(now);
                        now.saturating_duration_since(prev)
                            .as_secs_f32()
                            .clamp(0.0, 0.1)
                    }
                    Some(_) => 0.0,
                    None => {
                        out.last_anim_step = Some(now);
                        refresh_dt
                    }
                }
            } else {
                refresh_dt
            }
        } else {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
            0.0
        };

        if self.wm.has_pending_view_animation(output_id) {
            let _ = self.wm.tick_output(output_id, output_dt);
            self.drain_wm_effects_for_render_step(output_id);
        }

        let _ = self.animator.sync_and_step_output(
            &self.wm,
            output_id,
            output_dt,
            self.drag.active_window(),
        );
        if let Some(ws_id) = self.drag.direct_snap_workspace().or_else(|| {
            self.dock
                .is_resizing()
                .then(|| self.wm.active_workspace())
                .flatten()
        }) {
            if self
                .wm
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.output == output_id)
            {
                let _ = self.animator.snap_workspace(&self.wm, ws_id);
            }
        }

        // Re-sync `target_camera` after `wm.tick_output` may have moved `view_offset`.
        self.sync_output_camera_target(output_id);
        let snap_for_dock_drag = self.dock.is_resizing()
            && (self.wm.projection == CameraProjection::Perspective
                || self.wm.outputs.get(&output_id).is_some_and(|o| o.overview));
        if snap_for_dock_drag {
            let _ = self.screens.snap_camera_without_redraw(output_id);
        } else if self.screens.camera_needs_step(output_id) {
            let _ = self
                .screens
                .step_camera_without_redraw(output_id, output_dt);
        }

        let _ = self.step_empty_cue_for_output(output_id, output_dt, true);

        if self.active_overlay_output() == Some(output_id) {
            if self.palette.is_open() {
                let _ = self.palette.step_scroll(output_dt);
            }
            if self.settings.is_open() {
                let _ = self.settings.step_scroll(output_dt);
            }
            if self.guide.is_open() {
                let _ = self.guide.step_scroll(output_dt);
            }
            if self.viewer.is_open() {
                let _ = self.viewer.step_scroll(output_dt);
            }
        }

        // Shared multi-output `dock` scroll: guarded by monotonic `last_global_anim_step` so
        // rendering a 240 Hz output and a 60 Hz output never double-steps shared dock scroll.
        if self.output_has_expanded_dock(output_id) && self.dock.is_scroll_animating() {
            let global_dt = match self.last_global_anim_step {
                Some(prev) if now > prev => {
                    self.last_global_anim_step = Some(now);
                    now.saturating_duration_since(prev)
                        .as_secs_f32()
                        .clamp(0.0, 0.1)
                }
                Some(_) => 0.0,
                None => {
                    self.last_global_anim_step = Some(now);
                    refresh_dt
                }
            };
            if global_dt > 0.0 {
                let (dock_moved, dock_still_animating) = self.dock.step_scroll(global_dt);
                if dock_moved {
                    let siblings: Vec<OutputId> = self
                        .screens
                        .output_ids()
                        .into_iter()
                        .filter(|&sib| sib != output_id && self.output_has_expanded_dock(sib))
                        .collect();
                    for sib in siblings {
                        let _ = self.screens.mark_redraw_at(sib, now);
                    }
                }
                if !dock_still_animating {
                    self.last_global_anim_step = None;
                }
            }
        } else if !self.dock.is_scroll_animating() {
            self.last_global_anim_step = None;
        }
    }

    /// Direct animation step helper retained for unit tests that assert single-dt stepping
    /// (such as empty-viewport cue fade curves). Production frames step per-output at render time
    /// via [`Self::step_animations_for_output`].
    #[cfg(test)]
    pub(super) fn step_animations(&mut self, dt_secs: f32) -> bool {
        let anim_enabled = self.live_config.anim.enabled;
        let dt = dt_secs.clamp(0.0, 0.1);
        let mut animating = if anim_enabled {
            let wm_moved = self.wm.tick(dt);
            if wm_moved {
                self.drain_wm_effects_inner(true);
            }
            let (anim_moved, moved_outputs) =
                self.animator
                    .sync_and_step_outputs(&self.wm, dt, self.drag.active_window());
            for out_id in moved_outputs {
                self.screens.mark_redraw(out_id);
            }
            wm_moved | anim_moved
        } else {
            if self.wm.snap_views() {
                self.drain_wm_effects();
            }
            self.animator.snap_all(&self.wm);
            false
        };

        let output_ids = self.screens.output_ids();
        for out_id in output_ids {
            self.sync_output_camera_target(out_id);
            if anim_enabled {
                if self.screens.step_camera(out_id, dt) {
                    animating = true;
                }
            } else {
                self.screens.snap_camera(out_id);
            }
        }

        let tracked_outputs: Vec<OutputId> = self.outputs.keys().copied().collect();
        for out_id in tracked_outputs {
            let (changed, still_anim) = self.step_empty_cue_for_output(out_id, dt, anim_enabled);
            if changed {
                self.screens.mark_redraw(out_id);
            }
            if still_anim {
                animating = true;
            }
        }

        if self.palette.is_open() {
            let (moved, still_anim) = if anim_enabled {
                self.palette.step_scroll(dt)
            } else {
                (self.palette.snap_scroll(), false)
            };
            if moved || still_anim {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
            }
            animating |= still_anim;
        }
        if self.settings.is_open() {
            let (moved, still_anim) = if anim_enabled {
                self.settings.step_scroll(dt)
            } else {
                (self.settings.snap_scroll(), false)
            };
            if moved || still_anim {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
            }
            animating |= still_anim;
        }
        if self.guide.is_open() {
            let (moved, still_anim) = if anim_enabled {
                self.guide.step_scroll(dt)
            } else {
                (self.guide.snap_scroll(), false)
            };
            if moved || still_anim {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
            }
            animating |= still_anim;
        }
        if self.viewer.is_open() {
            let (moved, still_anim) = if anim_enabled {
                self.viewer.step_scroll(dt)
            } else {
                (self.viewer.snap_scroll(), false)
            };
            if moved || still_anim {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
            }
            animating |= still_anim;
        }
        {
            let (moved, still_anim) = if anim_enabled {
                self.dock.step_scroll(dt)
            } else {
                (self.dock.snap_scroll(), false)
            };
            if moved || still_anim {
                self.screens.mark_redraw_all();
            }
            animating |= still_anim;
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
        let res = self.tick_frame_inner(now, None);
        self.screens.set_tick_now(None);
        res
    }

    #[cfg(test)]
    pub(super) fn tick_frame_with_gpu(
        &mut self,
        now: Instant,
        gpu: &glyph_gpu::gpu::GpuContext,
    ) -> (ControlFlow, bool) {
        self.screens.set_tick_now(Some(now));
        let res = self.tick_frame_inner(now, Some(gpu));
        self.screens.set_tick_now(None);
        res
    }

    fn tick_frame_inner(
        &mut self,
        now: Instant,
        override_gpu: Option<&glyph_gpu::gpu::GpuContext>,
    ) -> (ControlFlow, bool) {
        if !self.prev_control_flow_poll {
            // Waking from an idle pause: mark non-animating outputs as `after_idle` so the idle
            // gap never counts as frame-pacing jank.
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
        self.flush_completed_gpu_releases_inner(override_gpu);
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
        let _remote_events = self.drain_remote_stream_events();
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
        // Upload/import frames and dirty-tile batches BEFORE `poll_providers` so failed GPU
        // imports/batches cancel their pending commit/ack before `WmState` observes them, and
        // final batches before `0 bps` idle render on THIS SAME tick without stranding.
        let _pixels_uploaded = self.upload_provider_pixels(override_gpu);
        let mut providers_damaged = self.poll_providers(dt);
        let fleet_spawn_dirty = self.drain_fleet_spawn_events();
        let repo_loads_dirty = self.drain_pending_repo_loads();
        self.drain_wm_effects();
        let (terminals_dirty, attached_any) = self.sync_terminals_with_attached();
        if attached_any {
            // Pump any newly-attached session on the same tick so pre-attach `has_news` is
            // cleared (no missed wake) and the first drawn frame shows its live screen.
            providers_damaged |= self.poll_providers(0.0);
            self.drain_wm_effects();
        }
        // Idempotent safety reconciliation for visibility, per-output `pace_hz`, and per-output
        // display DPI `scale_factor`: zero RPCs when unchanged.
        self.sync_provider_output_state();

        // Phase 1 & 2: Resident-program `on_tick` + deferred render-phase effects -> immediate
        // bounded micro-drain reconcile (cap = 3 passes).
        let mut live_phase_dirty = false;
        if cfg!(relax) {
            let mut phase2_batch = std::mem::take(&mut self.deferred_live_effects);
            if self.live.has_active_hook(glyph_live_api::HookKind::Tick) {
                let frame_interval = self.screens.min_frame_interval();
                let tick_dt = dt.min(frame_interval.as_secs_f32());
                let tick_snap = self.build_live_snapshot(None, tick_dt);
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

        // A glyph atlas that ran out of room is rebuilt at the start of a frame once due and
        // allowed; while waiting on cooldowns, `atlas_rebuild_deadline` sleeps cleanly via
        // `ControlFlow::WaitUntil`. Once due, frames are requested until the rebuild runs
        // (bounded by `ATLAS_TICKS_WITHOUT_FRAME` when all outputs are occluded or 0x0).
        let atlas_pending = self.atlas_rebuild_wants_frames(now);
        let offscreen_rendered = self.render_offscreen_providers(now);
        self.flush_provider_outboxes();
        self.flush_completed_gpu_releases_inner(override_gpu);

        let kill_expired = self.kill_arm.expire_if_due(now);
        let kill_arm_active = self.kill_arm.is_active(now);
        let kill_window_animating = self.kill_arm.is_window_armed(now, |target, id| {
            self.terminal_surface(target, id).is_some()
        });

        let autosave_ran = self.autosave.take_if_due(now);
        if autosave_ran {
            self.save_state_now();
        }

        // Animation target sync & per-output `OutputSync` scheduling.
        // When `anim.enabled == true`, animated visual poses are stepped at render time right
        // before `render_output(output_id)` (never here in `AboutToWait` right after the previous
        // present!). When `anim.enabled == false`, targets snap immediately with zero `dt`.
        let mut any_output_animating = false;
        let tracked_ids = self.screens.tracked_output_ids();
        if !self.live_config.anim.enabled {
            if self.wm.snap_views() {
                self.drain_wm_effects();
            }
            self.animator.snap_all(&self.wm);
            for &out_id in &tracked_ids {
                self.sync_output_camera_target(out_id);
                if self.screens.snap_camera_without_redraw(out_id) {
                    let _ = self.screens.mark_redraw_at(out_id, now);
                }
                let (cue_changed, _) = self.step_empty_cue_for_output(out_id, 0.0, false);
                if cue_changed {
                    let _ = self.screens.mark_redraw_at(out_id, now);
                }
                if let Some(out) = self.outputs.get_mut(&out_id) {
                    out.last_anim_step = None;
                }
            }
            let overlay_out = self.active_overlay_output();
            let mut overlay_snapped = false;
            if self.palette.is_open() {
                overlay_snapped |= self.palette.snap_scroll();
            }
            if self.settings.is_open() {
                overlay_snapped |= self.settings.snap_scroll();
            }
            if self.guide.is_open() {
                overlay_snapped |= self.guide.snap_scroll();
            }
            if self.viewer.is_open() {
                overlay_snapped |= self.viewer.snap_scroll();
            }
            if overlay_snapped {
                if let Some(out_id) = overlay_out {
                    let _ = self.screens.mark_redraw_at(out_id, now);
                }
            }
            if self.dock.snap_scroll() {
                self.screens.mark_redraw_all();
            }
            self.last_global_anim_step = None;
            // Even with `anim.enabled == false`, provider animations, kill-arm rings, live guests,
            // or a due atlas rebuild still schedule through `OutputSync`.
            for &out_id in &tracked_ids {
                if !self.screens.is_output_renderable(out_id) {
                    continue;
                }
                if self.output_has_animating_provider(out_id)
                    || kill_arm_active
                    || self.live_wants_tick()
                    || atlas_pending
                {
                    self.screens.mark_animating_at(out_id, now);
                    any_output_animating = true;
                }
            }
        } else {
            for &out_id in &tracked_ids {
                self.sync_output_camera_target(out_id);
                if !self.screens.is_output_renderable(out_id) {
                    if let Some(out) = self.outputs.get_mut(&out_id) {
                        out.last_anim_step = None;
                    }
                    continue;
                }
                if self.output_has_pending_animation(out_id, now) || atlas_pending {
                    self.screens.mark_animating_at(out_id, now);
                    any_output_animating = true;
                }
            }
            if !self.dock.is_scroll_animating() {
                self.last_global_anim_step = None;
            }
        }

        let providers_ms = providers_t0.elapsed().as_secs_f64() * 1000.0;
        let tick_ms = (tick_t0.elapsed().as_secs_f64() * 1000.0 - providers_ms).max(0.0);
        self.last_tick_phase_ms = tick_ms;
        self.last_providers_phase_ms = providers_ms;

        // Only genuine global event dirt marks every output. Per-output commits, metadata updates,
        // offscreen renders, and animations have already scheduled their exact owning output(s).
        let global_event_redraw = clipboard_reads_dirty
            || fleet_dirty
            || fleet_spawn_dirty
            || watchers_dirty
            || terminals_dirty
            || live_phase_dirty
            || kill_expired;
        if global_event_redraw {
            self.screens.mark_redraw_all();
        }
        let released_gated = self.screens.release_due_redraws(now);
        let gated_now = self.screens.take_gated_redraws();
        if gated_now > 0 {
            self.metrics.record_gated_redraws(gated_now);
        }

        let any_redraw_scheduled = global_event_redraw
            || any_output_animating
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
        if !only_readonly_control {
            self.metrics.record_wake(now);
        }

        let will_animate = any_output_animating
            || atlas_pending
            || kill_window_animating
            || self.live_wants_tick();
        self.prev_control_flow_poll = will_animate;

        // `WaylandFrame` and `DisplayLink` NEVER use `ControlFlow::WaitUntil` for animation
        // pacing — only deferred `TimerPaced` slots, autosave, kill-arm, GPU release callbacks,
        // and atlas-rebuild cooldown/retry timers fold into `WaitUntil`.
        let timer_deadline = self.screens.next_timer_deadline();
        let atlas_retry_deadline = (atlas_pending
            && timer_deadline.is_none()
            && !self.screens.any_hardware_vsync_renderable_output())
        .then(|| now + self.screens.min_frame_interval());
        let kill_arm_deadline = self
            .kill_arm
            .next_deadline()
            .map(|d| (now + Duration::from_millis(33)).min(d));
        let wait_deadline = [
            self.autosave.next_deadline(),
            kill_arm_deadline,
            self.atlas_rebuild_deadline(now),
            atlas_retry_deadline,
            timer_deadline,
        ]
        .into_iter()
        .flatten()
        .min();

        let flow = decide_control_flow(now, self.gpu_retirer.in_flight_count(), wait_deadline);
        (flow, should_exit)
    }
}

/// Choose the event-loop [`ControlFlow`] for the next turn: bounded `WaitUntil` ONLY when a
/// `TimerPaced` slot, GPU callback drain, or explicit timer (autosave, kill-arm, atlas cooldown)
/// is pending; `Wait` (0 Hz) otherwise — never `Poll`.
pub(crate) fn decide_control_flow(
    now: Instant,
    in_flight_gpu_callbacks: usize,
    wait_deadline: Option<Instant>,
) -> ControlFlow {
    let gpu_deadline = (in_flight_gpu_callbacks > 0).then(|| now + Duration::from_millis(2));
    match [gpu_deadline, wait_deadline].into_iter().flatten().min() {
        Some(deadline) => ControlFlow::WaitUntil(deadline),
        None => ControlFlow::Wait,
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn control_flow_uses_wait_until_only_for_timers_and_never_enters_poll() {
        let now = Instant::now();
        let slot = now + Duration::from_nanos(8_333_333); // 120 Hz TimerPaced slot

        let flow = decide_control_flow(now, 0, Some(slot));
        assert_eq!(flow, ControlFlow::WaitUntil(slot));
        assert_ne!(flow, ControlFlow::Poll);

        // 2 ms GPU callback drain preempts a later timer slot.
        assert_eq!(
            decide_control_flow(now, 1, Some(slot)),
            ControlFlow::WaitUntil(now + Duration::from_millis(2))
        );

        // No timer pending (WaylandFrame, DisplayLink, or idle) -> ControlFlow::Wait (0 Hz).
        assert_eq!(decide_control_flow(now, 0, None), ControlFlow::Wait);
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
    fn early_returns_clear_needs_redraw_and_keep_timer_slot_clean() {
        let dir = crate::app::control::tests::private_dir("defer-paced-anim");
        let (mut app, out_a, _ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
        let interval_60 = Duration::from_micros(16_667);
        app.screens.set_test_output_sync_mode(
            out_a,
            crate::screens::OutputSyncMode::TimerPaced,
            interval_60,
        );
        app.screens.set_test_output_sync_mode(
            out_b,
            crate::screens::OutputSyncMode::TimerPaced,
            interval_60,
        );
        let t0 = Instant::now();
        settle_and_clear_redraws(&mut app, out_a, out_b, t0);

        // Present Output A at t0 and mark a deferred event redraw on Output A due at `t0 + 16.667 ms`.
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        let due = t0 + interval_60;
        let _ = app
            .screens
            .mark_redraw_at(out_a, t0 + Duration::from_millis(1));
        assert!(app.screens.is_redraw_deferred(out_a));

        // 1. Output B receives a non-retrying acquire failure (`Validation`) while marked dirty
        //    -> must enter `acquire_held` and clear `needs_redraw(out_b)` while Output A keeps
        //    sleeping cleanly to `due`.
        app.screens.mark_redraw_unpaced(out_b);
        assert!(app.screens.needs_redraw(out_b));
        let rec = app
            .render_output_acquire_failure_for_test(out_b, wgpu::CurrentSurfaceTexture::Validation)
            .expect("renderable output runs forward pass");
        assert!(!rec.reconfigure && !rec.request_redraw);
        assert!(app.screens.is_acquire_held(out_b));
        assert!(!app.screens.needs_redraw(out_b));

        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(2));
        assert_eq!(flow, ControlFlow::WaitUntil(due));

        // Recover Output B before exercising 0x0 and occlusion preflight clears.
        app.present_output_for_test(out_b);
        assert!(!app.screens.is_acquire_held(out_b));

        // 2. Output B becomes 0x0 while dirty -> preflight clears `needs_redraw(out_b)`.
        app.screens.mark_redraw_unpaced(out_b);
        app.screens.set_test_inner_size(out_b, (0, 0));
        if let Some(st) = app.screens.draw_state_mut(out_b) {
            st.needs_redraw = true;
        }
        assert_eq!(app.render_output_preflight(out_b), None);
        assert!(!app.screens.needs_redraw(out_b));

        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(4));
        assert_eq!(flow, ControlFlow::WaitUntil(due));

        // 3. Output B is occluded while dirty -> preflight clears `needs_redraw(out_b)`.
        app.screens.set_test_inner_size(out_b, (1280, 800));
        app.screens.mark_redraw_unpaced(out_b);
        app.on_output_occluded(out_b, true);
        assert!(!app.screens.needs_redraw(out_b));

        let (flow, _) = app.tick_frame(t0 + Duration::from_millis(6));
        assert_eq!(flow, ControlFlow::WaitUntil(due));
    }

    #[test]
    fn event_driven_frame_pacer_gates_releases_preserves_credits_and_separates_outputs() {
        use crate::providers::terminal::DEFAULT_CELL_SIZE;
        use crate::screens::RedrawSchedule;
        use term_cells::Screen;
        use term_session::Role;

        let dir = crate::app::control::tests::private_dir("event-frame-pacer");
        let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);

        let interval_60 = Duration::from_micros(16_667);
        let interval_120 = Duration::from_micros(8_333);

        // Configure out_a as 60 Hz TimerPaced output and out_b as WaylandFrame first.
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

        let take_sent_a = |app: &mut StageApp| match app.providers.get_mut(&sid_a) {
            Some(HostProvider::Terminal(t)) => t.take_mock_sent_for_test(),
            _ => panic!("missing mock terminal A"),
        };

        let t0 = Instant::now();
        settle_and_clear_redraws(&mut app, out_a, out_b, t0);
        let _ = take_sent_a(&mut app);

        // 1. Present out_a (acquire at t0) -> event mark at t0 + 5 ms is Gated(t0 + refresh),
        //    needs_redraw == true, redraw_requests unchanged, gated incremented, and
        //    tick_frame(t0 + 5 ms) returns WaitUntil(slot).
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        let expected_slot = t0 + interval_60;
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

        // 3. Unpaced recovery mark bypasses the gate immediately.
        let t1 = expected_slot + Duration::from_millis(1);
        assert!(app.present_output_at_for_test(out_a, t1).is_some());
        let req_a1 = app.screens.redraw_requests(out_a);
        app.screens.mark_redraw_unpaced(out_a);
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_a1 + 1,
            "unpaced recovery mark must bypass the frame gate"
        );
        assert!(!app.screens.is_redraw_deferred(out_a));

        // 4 & 5. Mock terminal with news on a deferred output: redraw waits until `slot2`,
        //        and occluding while deferred yields `needs_redraw == false`, zero OS redraws,
        //        and dispatches `Visibility(false)` (`Op::Suspend`) once!
        let t2 = t1 + Duration::from_millis(40);
        assert!(app.present_output_at_for_test(out_a, t2).is_some());
        let slot2 = t2 + interval_60;
        let req_a2 = app.screens.redraw_requests(out_a);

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

        // Release at slot2 and present.
        let _ = app.tick_frame(slot2);
        assert_eq!(app.screens.redraw_requests(out_a), req_a2 + 1);
        assert!(app.present_output_at_for_test(out_a, slot2).is_some());

        // Scenario 4: Occlude while deferred -> needs_redraw == false, 0 OS redraws, and
        // `Visibility(false)` dispatched cleanly (idempotently).
        let t3 = slot2 + Duration::from_millis(40);
        assert!(app.present_output_at_for_test(out_a, t3).is_some());
        let req_a3 = app.screens.redraw_requests(out_a);
        let _ = take_sent_a(&mut app);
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
            take_sent_a(&mut app),
            vec![crate::providers::terminal::MockSent::Visibility(false)],
            "occluded deferred output must suspend terminal via Visibility(false) exactly once"
        );
        // Un-occlude for scenario 7 -> resumes via Visibility(true).
        app.on_output_occluded(out_a, false);
        assert_eq!(
            take_sent_a(&mut app),
            vec![crate::providers::terminal::MockSent::Visibility(true)],
            "un-occluding output must resume terminal via Visibility(true) exactly once"
        );
        app.screens.clear_redraw(out_a);

        // 6. Compositor-paced (WaylandFrame) output out_b: event mark at t4 + 5 ms is NOT gated.
        let t4 = t3 + Duration::from_millis(40);
        assert!(app.present_output_at_for_test(out_b, t4).is_some());
        let req_b0 = app.screens.redraw_requests(out_b);
        assert_eq!(
            app.screens
                .mark_redraw_at(out_b, t4 + Duration::from_millis(5)),
            RedrawSchedule::Request,
            "compositor-paced (WaylandFrame) output must NOT be gated"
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
        let slot_a = t5_multi + interval_60;
        let slot_b = t5_multi + interval_120;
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

        // At slot_b (~8.3 ms), ONLY 120 Hz out_b releases; 60 Hz out_a stays gated until slot_a!
        let (flow_m1, _) = app.tick_frame(slot_b);
        assert_eq!(flow_m1, ControlFlow::WaitUntil(slot_a));
        assert_eq!(app.screens.redraw_requests(out_b), req_b_m + 1);
        assert_eq!(app.screens.redraw_requests(out_a), req_a_m);

        // At slot_a (~16.7 ms), 60 Hz out_a releases too!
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

    #[test]
    fn display_link_stage_app_end_to_end_frame0_burst_late_guard_idle_and_occlusion() {
        use crate::output_sync::{DisplayLinkState, OutputSyncMode};

        let dir = crate::app::control::tests::private_dir("display-link-e2e");
        let (mut app, out_a, ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
        let interval_60 = Duration::from_micros(16_667);
        app.screens
            .set_test_output_sync_mode(out_a, OutputSyncMode::DisplayLink, interval_60);
        app.screens
            .set_test_output_sync_mode(out_b, OutputSyncMode::DisplayLink, interval_60);

        let (_win_a, sid_a) = open_waiting_terminal_on(
            &mut app,
            ws_a1,
            "dl-term",
            "dl",
            SplitPlacement::Default,
            true,
        );
        let origin = Instant::now();
        app.screens.set_test_media_origin(origin);
        settle_and_clear_redraws(&mut app, out_a, out_b, origin);

        // 1. Idle -> Frame 0 immediate (0 ms wait), stays Idle, ControlFlow::Wait.
        let t_f0 = origin + Duration::from_secs(1);
        let req0 = app.screens.redraw_requests(out_a);
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
            t.wait("key-1");
        }
        let (flow0, _) = app.tick_frame(t_f0);
        assert_eq!(flow0, ControlFlow::Wait);
        assert_eq!(app.screens.redraw_requests(out_a), req0 + 1);
        assert_eq!(
            app.screens.sync_state(out_a).unwrap().dl_state,
            DisplayLinkState::Idle
        );

        // Present Frame 0 late (0.8 ms before V_1 = 1.016667 s) at t = 1.015867 s.
        let t_present_late = origin + Duration::from_micros(1_015_867);
        assert!(app
            .present_output_at_for_test(out_a, t_present_late)
            .is_some());
        assert_eq!(
            app.screens.sync_state(out_a).unwrap().dl_state,
            DisplayLinkState::Idle
        );

        // 2. Burst commit #2 arrives 0.3 ms later -> unpauses DisplayLink (Active), coalesces
        //    without calling immediate OS redraw, and stays ControlFlow::Wait!
        let req1 = app.screens.redraw_requests(out_a);
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
            t.wait("key-2");
        }
        let (flow1, _) = app.tick_frame(t_present_late + Duration::from_micros(300));
        assert_eq!(flow1, ControlFlow::Wait);
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req1,
            "burst commit < refresh must coalesce into DisplayLink without immediate redraw"
        );
        let st1 = app.screens.sync_state(out_a).unwrap();
        assert_eq!(st1.dl_state, DisplayLinkState::Active);
        assert!(st1.dl_dirty);

        // 3. Hardware VSync D_1 at 1.016667 s (<= 1.015867 + 0.0015): 1.5 ms late-arrival guard
        //    skips drawing on D_1 while staying Active!
        let d1_time = origin + Duration::from_micros(1_016_667);
        assert!(
            !app.handle_output_vsync_at(out_a, 1.016_667, 1.0 / 60.0, d1_time),
            "late-arrival guard must skip drawing on D_1"
        );
        assert_eq!(app.screens.redraw_requests(out_a), req1);
        assert_eq!(
            app.screens.sync_state(out_a).unwrap().dl_state,
            DisplayLinkState::Active
        );

        // 4. Hardware VSync D_2 at 1.033333 s -> consumes dirty and draws Frame 1!
        let d2_time = origin + Duration::from_micros(1_033_333);
        assert!(
            app.handle_output_vsync_at(out_a, 1.033_333, 1.0 / 60.0, d2_time),
            "D_2 must draw coalesced burst frame"
        );
        assert_eq!(app.screens.redraw_requests(out_a), req1 + 1);
        assert!(app
            .present_output_at_for_test(out_a, d2_time + Duration::from_millis(2))
            .is_some());

        // 5. Next clean VSync D_3 at 1.050000 s (!dirty && !animating) -> pauses DisplayLink
        //    (Idle, 0 Hz) and clears last_present_t!
        let d3_time = origin + Duration::from_micros(1_050_000);
        assert!(!app.handle_output_vsync_at(out_a, 1.050_000, 1.0 / 60.0, d3_time));
        let st_idle = app.screens.sync_state(out_a).unwrap();
        assert_eq!(st_idle.dl_state, DisplayLinkState::Idle);
        assert_eq!(st_idle.dl_last_present_t, None);

        // 6. Enter Active again via burst, then occlude -> pauses DisplayLink immediately;
        //    un-occlude draws immediate unpaced Frame 0!
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
            t.wait("pre-occ-1");
        }
        let _ = app.tick_frame(d3_time + Duration::from_millis(20));
        assert!(app
            .present_output_at_for_test(out_a, d3_time + Duration::from_millis(21))
            .is_some());
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
            t.wait("pre-occ-2");
        }
        let _ = app.tick_frame(d3_time + Duration::from_millis(25));
        assert_eq!(
            app.screens.sync_state(out_a).unwrap().dl_state,
            DisplayLinkState::Active
        );
        app.on_output_occluded(out_a, true);
        let st_occ = app.screens.sync_state(out_a).unwrap();
        assert_eq!(st_occ.dl_state, DisplayLinkState::Idle);
        assert!(!st_occ.dl_dirty);
        assert_eq!(st_occ.dl_last_present_t, None);

        let req_before_unocc = app.screens.redraw_requests(out_a);
        app.on_output_occluded(out_a, false);
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_before_unocc + 1,
            "un-occlude must request an immediate unpaced Frame 0 without waiting on a paused link"
        );
    }

    #[test]
    fn wayland_frame_animations_rearm_post_present_and_keep_control_flow_wait() {
        use crate::output_sync::OutputSyncMode;

        let dir = crate::app::control::tests::private_dir("wayland-frame-anim");
        let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);
        app.live_config.anim.enabled = true;
        app.animator.set_config(app.live_config.anim.clone());
        let interval_165 = Duration::from_nanos(6_060_606);
        app.screens
            .set_test_output_sync_mode(out_a, OutputSyncMode::WaylandFrame, interval_165);
        app.screens
            .set_test_output_sync_mode(out_b, OutputSyncMode::WaylandFrame, interval_165);

        let (win_a, _sid_a) = open_waiting_terminal_on(
            &mut app,
            ws_a1,
            "wl-anim-a",
            "a",
            SplitPlacement::Default,
            true,
        );
        let (_win_b, _sid_b) = open_waiting_terminal_on(
            &mut app,
            ws_a1,
            "wl-anim-b",
            "b",
            SplitPlacement::Vertical,
            false,
        );
        let (_win_c, _sid_c) = open_waiting_terminal_on(
            &mut app,
            ws_b1,
            "wl-anim-c",
            "c",
            SplitPlacement::Default,
            false,
        );
        app.drain_wm_effects();
        let _ = app.wm.snap_views();
        app.animator.snap_all(&app.wm);
        let mut now = Instant::now();
        let _ = app.tick_frame(now);
        assert!(app.present_output_at_for_test(out_a, now).is_some());
        assert!(app.present_output_at_for_test(out_b, now).is_some());
        now += Duration::from_millis(20);
        let _ = app.tick_frame(now);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(
            !app.screens.needs_redraw(out_b),
            "out_b still dirty: view_anim={} win_anim={} cam={} cue={} prov={} dock={}",
            app.wm.has_pending_view_animation(out_b),
            app.animator.has_pending_for_output(&app.wm, out_b, None),
            app.screens.camera_needs_step(out_b),
            app.empty_cue_needs_step(out_b),
            app.output_has_animating_provider(out_b),
            app.dock.is_scroll_animating()
        );

        // Start a 2D Ortho fullscreen animation on WaylandFrame out_a (already focused).
        let tiled_w = app.wm.windows[&win_a].bounds.width;
        app.wm.dispatch(WmAction::ToggleFullscreen);
        app.drain_wm_effects();
        let target_w = app.wm.windows[&win_a].bounds.width;
        assert!(target_w > tiled_w + 10.0);

        now += Duration::from_millis(20);
        // Initial `ToggleFullscreen` emits a one-time WM relayout damage across outputs; present
        // `out_b` once so it is clean & idle while `out_a` runs its multi-frame 165 Hz ease.
        assert!(app.present_output_at_for_test(out_b, now).is_some());
        let req_b_0 = app.screens.redraw_requests(out_b);

        // tick_frame MUST return ControlFlow::Wait (zero WaitUntil anim timer on Wayland!).
        let (flow0, _) = app.tick_frame(now);
        assert_eq!(
            flow0,
            ControlFlow::Wait,
            "WaylandFrame must never arm a WaitUntil animation timer"
        );
        assert!(app.screens.needs_redraw(out_a));
        assert!(!app.screens.needs_redraw(out_b));
        assert_eq!(app.screens.redraw_requests(out_b), req_b_0);

        // Presenting while still animating immediately re-arms window.request_redraw() post-present
        // (held by winit until wl_callback.done), and subsequent tick_frame stays ControlFlow::Wait!
        let mut converged = false;
        for _ in 0..240 {
            let req_before = app.screens.redraw_requests(out_a);
            now += interval_165;
            assert!(app.present_output_at_for_test(out_a, now).is_some());
            let (flow, _) = app.tick_frame(now + Duration::from_micros(500));
            assert_eq!(
                flow,
                ControlFlow::Wait,
                "WaylandFrame must stay ControlFlow::Wait across every animation frame"
            );
            assert!(
                !app.screens.needs_redraw(out_b),
                "animating WaylandFrame out_a must never wake idle sibling out_b"
            );
            assert_eq!(app.screens.redraw_requests(out_b), req_b_0);
            if app.animator.visual_window(&app.wm.windows[&win_a]).bounds
                == app.wm.windows[&win_a].bounds
            {
                assert!(
                    !app.screens.needs_redraw(out_a),
                    "settled WaylandFrame animation must stop re-arming (true 0 Hz)"
                );
                assert_eq!(app.screens.redraw_requests(out_a), req_before);
                converged = true;
                break;
            }
            assert!(
                app.screens.needs_redraw(out_a),
                "in-flight WaylandFrame animation must re-arm request_redraw() post-present"
            );
            assert_eq!(app.screens.redraw_requests(out_a), req_before + 1);
        }
        assert!(converged, "WaylandFrame animation must converge cleanly");
    }

    #[test]
    fn timer_paced_unifies_events_and_animations_drift_free_over_30_frames_and_snaps_on_vsync_block(
    ) {
        use crate::output_sync::OutputSyncMode;

        let dir = crate::app::control::tests::private_dir("timer-paced-drift-free");
        let (mut app, out_a, ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
        app.live_config.anim.enabled = true;
        app.animator.set_config(app.live_config.anim.clone());
        let refresh = Duration::from_micros(16_667);
        app.screens
            .set_test_output_sync_mode(out_a, OutputSyncMode::TimerPaced, refresh);
        app.screens
            .set_test_output_sync_mode(out_b, OutputSyncMode::TimerPaced, refresh);

        // Open 2 windows on out_a and start a smooth fullscreen ease so out_a animates for >30 frames
        // at a gentle ease rate (`pose_ease_rate = 1.5`).
        app.live_config.anim.pose_ease_rate = 1.5;
        app.animator.set_config(app.live_config.anim.clone());
        let (win_a, _sid_a) =
            open_waiting_terminal_on(&mut app, ws_a1, "tp-a", "a", SplitPlacement::Default, true);
        let (_win_b, _sid_b) = open_waiting_terminal_on(
            &mut app,
            ws_a1,
            "tp-b",
            "b",
            SplitPlacement::Vertical,
            false,
        );
        app.drain_wm_effects();
        app.animator.snap_all(&app.wm);
        app.screens.clear_redraw(out_a);
        app.screens.clear_redraw(out_b);

        app.wm.dispatch(WmAction::FocusWindow(win_a));
        app.wm.dispatch(WmAction::ToggleFullscreen);
        app.drain_wm_effects();

        let t0 = Instant::now();
        let _ = app.tick_frame(t0);
        assert!(app
            .present_output_with_acquire_for_test(out_a, t0, Duration::from_micros(200))
            .is_some());
        let mut expected_slot = t0 + refresh;
        assert_eq!(app.screens.next_slot(out_a), Some(expected_slot));

        // 30 consecutive frames with realistic 0..2.5 ms OS timer wakeup jitter and fast acquire
        // (< 0.25 * refresh): unified slot MUST stay pinned to `t0 + k * refresh` (zero -1 ms drift!).
        for frame in 1..=30u32 {
            // Mid-interval tick before slot returns WaitUntil(expected_slot) and does NOT fire early.
            let mid = expected_slot - Duration::from_millis(5);
            let (flow_mid, _) = app.tick_frame(mid);
            assert_eq!(flow_mid, ControlFlow::WaitUntil(expected_slot));
            assert!(app.screens.is_redraw_deferred(out_a));

            let jitter = Duration::from_micros(u64::from((frame * 521) % 2_500));
            let wake_at = expected_slot + jitter;
            let (flow_due, _) = app.tick_frame(wake_at);
            assert_eq!(flow_due, ControlFlow::Wait);
            assert!(!app.screens.is_redraw_deferred(out_a));
            assert!(app
                .present_output_with_acquire_for_test(
                    out_a,
                    wake_at + Duration::from_micros(150),
                    Duration::from_micros(150),
                )
                .is_some());
            expected_slot += refresh;
            assert_eq!(
                app.screens.next_slot(out_a),
                Some(expected_slot),
                "TimerPaced drifted on frame {frame}"
            );
        }
        assert_eq!(app.screens.next_slot(out_a), Some(t0 + refresh * 31));

        // Now simulate a VSync acquire block (`acquire_duration = 6 ms > 0.25 * 16.667 ms`):
        // next_slot MUST snap to `acquire_end + refresh`!
        let _ = app.tick_frame(expected_slot);
        let snap_end = expected_slot + Duration::from_millis(6);
        assert!(app
            .present_output_with_acquire_for_test(out_a, snap_end, Duration::from_millis(6))
            .is_some());
        assert_eq!(
            app.screens.next_slot(out_a),
            Some(snap_end + refresh),
            "acquire_ms > 0.25 * refresh must snap TimerPaced slot to acquire_end + refresh"
        );
    }

    #[test]
    fn render_time_animation_stepping_uses_real_vsync_dt_and_never_double_steps_mixed_rate_outputs()
    {
        use crate::output_sync::OutputSyncMode;

        let dir = crate::app::control::tests::private_dir("render-time-anim-mixed-rate");
        let (mut app, out_fast, ws_fast, out_slow, ws_slow) = two_output_app(&dir.0);
        app.live_config.anim.enabled = true;
        app.animator.set_config(app.live_config.anim.clone());

        let interval_240 = Duration::from_nanos(4_166_667); // 240 Hz
        let interval_60 = Duration::from_micros(16_667); // 60 Hz
        app.screens
            .set_test_output_sync_mode(out_fast, OutputSyncMode::WaylandFrame, interval_240);
        app.screens
            .set_test_output_sync_mode(out_slow, OutputSyncMode::WaylandFrame, interval_60);
        app.screens.register_test_camera(out_fast, (1280.0, 800.0));
        app.screens.register_test_camera(out_slow, (1280.0, 800.0));
        app.sync_and_snap_camera(out_fast);
        app.sync_and_snap_camera(out_slow);

        let (win_fast, _) = open_waiting_terminal_on(
            &mut app,
            ws_fast,
            "fast-a",
            "fast-a",
            SplitPlacement::Default,
            true,
        );
        let (_win_fast2, _) = open_waiting_terminal_on(
            &mut app,
            ws_fast,
            "fast-b",
            "fast-b",
            SplitPlacement::Vertical,
            false,
        );
        let (_win_slow, _) = open_waiting_terminal_on(
            &mut app,
            ws_slow,
            "slow-a",
            "slow-a",
            SplitPlacement::Default,
            false,
        );
        app.drain_wm_effects();
        app.animator.snap_all(&app.wm);
        app.sync_and_snap_camera(out_fast);
        app.sync_and_snap_camera(out_slow);
        let t_settle = Instant::now();
        let _ = app.tick_frame(t_settle);
        app.screens.clear_redraw(out_fast);
        app.screens.clear_redraw(out_slow);

        // 1. Trigger animation ONLY on 240 Hz out_fast (fullscreen + overview camera zoom).
        let tiled_w = app.wm.windows[&win_fast].bounds.width;
        app.wm.dispatch(WmAction::FocusWindow(win_fast));
        app.wm.dispatch(WmAction::ToggleFullscreen);
        app.drain_wm_effects();
        let target_w = app.wm.windows[&win_fast].bounds.width;
        assert!(target_w > tiled_w + 10.0);

        let t0 = t_settle + Duration::from_millis(20);
        let req_slow_0 = app.screens.redraw_requests(out_slow);

        // `tick_frame` (AboutToWait) MUST NOT step animation poses prematurely (`dt ≈ 1 ms` bug!).
        let (flow0, _) = app.tick_frame(t0);
        assert_eq!(flow0, ControlFlow::Wait);
        assert_eq!(
            app.animator
                .visual_window(&app.wm.windows[&win_fast])
                .bounds
                .width,
            tiled_w,
            "AboutToWait tick_frame must NOT step animated poses before render_output"
        );
        assert_eq!(
            app.screens.redraw_requests(out_slow),
            req_slow_0,
            "animating 240 Hz out_fast must NEVER wake idle 60 Hz out_slow"
        );

        // Render Frame 0 at t0, then tick_frame 1 ms later (AboutToWait post-present tail):
        // pose advances on Frame 0 render, and stays IDENTICAL across AboutToWait at t0 + 1 ms!
        assert!(app.present_output_at_for_test(out_fast, t0).is_some());
        let w_after_f0 = app
            .animator
            .visual_window(&app.wm.windows[&win_fast])
            .bounds
            .width;
        assert!(w_after_f0 > tiled_w && w_after_f0 < target_w);
        let _ = app.tick_frame(t0 + Duration::from_millis(1));
        assert_eq!(
            app.animator
                .visual_window(&app.wm.windows[&win_fast])
                .bounds
                .width,
            w_after_f0,
            "AboutToWait at t0 + 1 ms must NOT advance pose by dt = 1 ms"
        );

        // Render Frame 1 at real 240 Hz VSync (t0 + 4.167 ms) -> advances by exact 4.167 ms dt!
        let t1 = t0 + interval_240;
        assert!(app.present_output_at_for_test(out_fast, t1).is_some());
        let w_after_f1 = app
            .animator
            .visual_window(&app.wm.windows[&win_fast])
            .bounds
            .width;
        let expected_alpha =
            1.0 - (-app.live_config.anim.pose_ease_rate * interval_240.as_secs_f32()).exp();
        let expected_w_f1 = w_after_f0 + (target_w - w_after_f0) * expected_alpha;
        assert!(
            (w_after_f1 - expected_w_f1).abs() < 1e-3,
            "Frame 1 must step with exact VSync dt ({interval_240:?}): got {w_after_f1}, expected {expected_w_f1}"
        );
        assert_eq!(
            app.screens.redraw_requests(out_slow),
            req_slow_0,
            "240 Hz render must never wake 60 Hz sibling output"
        );

        // Exit fullscreen on out_fast so its dock sidebar is visible again, and populate enough
        // windows on a background workspace so `OTHER WINDOWS` genuinely overflows the dock
        // viewport (keeping live `build_hud_layers` -> `sync_scroll_bounds` max_scroll > 0).
        app.wm.dispatch(WmAction::ToggleFullscreen);
        let ws_bg = app.wm.create_workspace(out_fast, "bg-scroll").unwrap();
        for i in 0..30u32 {
            let _ = open_waiting_terminal_on(
                &mut app,
                ws_bg,
                &format!("scroll-pad-{i}"),
                &format!("pad-{i}"),
                SplitPlacement::Default,
                false,
            );
        }
        app.drain_wm_effects();
        let _ = app.wm.snap_views();
        app.animator.snap_all(&app.wm);
        app.sync_and_snap_camera(out_fast);
        app.sync_and_snap_camera(out_slow);
        let t_prep_scroll = t1 + Duration::from_millis(25);
        assert!(app
            .present_output_at_for_test(out_fast, t_prep_scroll)
            .is_some());
        assert!(app
            .present_output_at_for_test(out_slow, t_prep_scroll)
            .is_some());
        let group_bounds = app.outputs[&out_fast].dock_scroll_bounds.hidden_terminals;
        assert!(
            group_bounds.content_height > group_bounds.viewport_height + 200.0,
            "dock GROUPS list must overflow viewport for real scroll test: {group_bounds:?}"
        );

        // 2. Shared dock scroll across 240 Hz out_fast AND 60 Hz out_slow:
        //    build an identical standalone reference DockController stepped once by total elapsed
        //    time (opening 4.167 ms + 4 * 4.167 ms = 20.833 ms) to prove ZERO double-stepping
        //    when out_fast renders 4 frames and out_slow renders at t = 16.667 ms!
        let t_scroll0 = t_prep_scroll + Duration::from_millis(50);
        app.dock.start_hidden_scroll_ease_for_test(
            group_bounds.content_height,
            group_bounds.viewport_height,
            4.0,
            t_scroll0,
        );
        assert!(app.dock.is_scroll_animating());

        let mut reference_dock = crate::dock::DockController::default();
        reference_dock.start_hidden_scroll_ease_for_test(
            group_bounds.content_height,
            group_bounds.viewport_height,
            4.0,
            t_scroll0,
        );

        // Frame 0 on out_fast at t_scroll0 (opening dt = interval_240), then simultaneous Frame 0
        // on out_slow at the EXACT same instant t_scroll0 -> monotonic guard gives global_dt = 0.0!
        assert!(app
            .present_output_at_for_test(out_fast, t_scroll0)
            .is_some());
        let _ = reference_dock.step_scroll(interval_240.as_secs_f32());
        let px_after_fast0 = app.dock.hidden_scroll_px();
        assert!(
            (px_after_fast0 - reference_dock.hidden_scroll_px()).abs() < 1e-4,
            "opening dock scroll frame must match reference: got {px_after_fast0}, ref {}",
            reference_dock.hidden_scroll_px()
        );
        assert!(app
            .present_output_at_for_test(out_slow, t_scroll0)
            .is_some());
        assert_eq!(
            app.dock.hidden_scroll_px(),
            px_after_fast0,
            "rendering out_slow at same timestamp must NOT double-step shared dock scroll"
        );

        // Advance 4 frames on 240 Hz out_fast (total +16.667 ms), then 1 frame on 60 Hz out_slow
        // at t_scroll0 + 16.667 ms: out_slow draws the exact monotonic pose with ZERO double-step!
        for k in 1..=4u32 {
            let tk = t_scroll0 + interval_240 * k;
            assert!(app.present_output_at_for_test(out_fast, tk).is_some());
            let _ = reference_dock.step_scroll(interval_240.as_secs_f32());
        }
        let px_before_slow = app.dock.hidden_scroll_px();
        let t_slow1 = t_scroll0 + interval_240 * 4;
        assert!(app.present_output_at_for_test(out_slow, t_slow1).is_some());
        assert_eq!(
            app.dock.hidden_scroll_px(),
            px_before_slow,
            "60 Hz out_slow render at t_slow1 must NOT double-step shared dock scroll"
        );
        assert!(
            (app.dock.hidden_scroll_px() - reference_dock.hidden_scroll_px()).abs() < 1e-3,
            "mixed-rate shared dock scroll must equal single-timeline monotonic ease: got {}, ref {}",
            app.dock.hidden_scroll_px(),
            reference_dock.hidden_scroll_px()
        );
    }

    #[test]
    fn mixed_rate_display_link_dock_scroll_settle_notifies_slower_sibling_output() {
        use crate::output_sync::{DisplayLinkState, OutputSyncMode};

        let dir = crate::app::control::tests::private_dir("mixed-rate-dl-dock-settle");
        let (mut app, out_fast, ws_fast, out_slow, ws_slow) = two_output_app(&dir.0);
        app.live_config.anim.enabled = true;
        app.animator.set_config(app.live_config.anim.clone());

        let interval_120 = Duration::from_nanos(8_333_333); // 120 Hz
        let interval_60 = Duration::from_micros(16_667); // 60 Hz
        app.screens
            .set_test_output_sync_mode(out_fast, OutputSyncMode::DisplayLink, interval_120);
        app.screens
            .set_test_output_sync_mode(out_slow, OutputSyncMode::DisplayLink, interval_60);
        app.screens.register_test_camera(out_fast, (1280.0, 800.0));
        app.screens.register_test_camera(out_slow, (1280.0, 800.0));
        app.sync_and_snap_camera(out_fast);
        app.sync_and_snap_camera(out_slow);

        // Populate enough background windows so the shared dock GROUPS list overflows the
        // viewport on both outputs (preserving real `build_hud_layers` scroll bounds).
        let _ = open_waiting_terminal_on(
            &mut app,
            ws_fast,
            "dl-fast-a",
            "fast-a",
            SplitPlacement::Default,
            true,
        );
        let _ = open_waiting_terminal_on(
            &mut app,
            ws_slow,
            "dl-slow-a",
            "slow-a",
            SplitPlacement::Default,
            false,
        );
        let ws_bg = app.wm.create_workspace(out_fast, "bg-dl-scroll").unwrap();
        for i in 0..30u32 {
            let _ = open_waiting_terminal_on(
                &mut app,
                ws_bg,
                &format!("dl-pad-{i}"),
                &format!("pad-{i}"),
                SplitPlacement::Default,
                false,
            );
        }
        app.drain_wm_effects();
        let _ = app.wm.snap_views();
        app.animator.snap_all(&app.wm);
        app.sync_and_snap_camera(out_fast);
        app.sync_and_snap_camera(out_slow);

        let origin = Instant::now();
        app.screens.set_test_media_origin(origin);
        assert!(app.output_has_expanded_dock(out_fast));
        assert!(app.output_has_expanded_dock(out_slow));
        assert!(app.present_output_at_for_test(out_fast, origin).is_some());
        assert!(app.present_output_at_for_test(out_slow, origin).is_some());
        app.screens.clear_redraw(out_fast);
        app.screens.clear_redraw(out_slow);

        let group_bounds = app.outputs[&out_fast].dock_scroll_bounds.hidden_terminals;
        assert!(
            group_bounds.content_height > group_bounds.viewport_height + 200.0,
            "dock GROUPS list must overflow viewport: {group_bounds:?}"
        );

        // Start a shared dock scroll ease at t = 1.000 s. Both 120 Hz and 60 Hz outputs present
        // Frame 0 and transition DisplayLink Idle -> Active.
        let t0 = origin + Duration::from_secs(1);
        app.dock.start_hidden_scroll_ease_for_test(
            group_bounds.content_height,
            group_bounds.viewport_height,
            4.0,
            t0,
        );
        assert!(app.dock.is_scroll_animating());
        let _ = app.tick_frame(t0);
        assert!(app.present_output_at_for_test(out_fast, t0).is_some());
        assert!(app.present_output_at_for_test(out_slow, t0).is_some());
        assert_eq!(
            app.screens.sync_state(out_fast).unwrap().dl_state,
            DisplayLinkState::Active
        );
        assert_eq!(
            app.screens.sync_state(out_slow).unwrap().dl_state,
            DisplayLinkState::Active
        );

        // Drive 120 Hz VSyncs on out_fast (`t0 + k * 8.333 ms`) and offset 60 Hz VSyncs on
        // out_slow (`t0 + 4 ms + m * 16.667 ms`, strictly interleaved between 120 Hz ticks)
        // until out_fast snaps dock scroll to its final settled offset!
        let mut slow_last_drawn_px = app.dock.hidden_scroll_px();
        let mut next_fast = t0 + interval_120;
        let mut next_slow = t0 + Duration::from_millis(4) + interval_60;
        let mut settled_on_fast = false;
        let mut req_slow_at_settle = 0;

        for _ in 0..240 {
            if next_fast <= next_slow {
                let ts_fast = next_fast.duration_since(origin).as_secs_f64();
                assert!(
                    app.handle_output_vsync_at(out_fast, ts_fast, 1.0 / 120.0, next_fast),
                    "120 Hz out_fast must draw while dock scroll is animating"
                );
                let req_slow_before = app.screens.redraw_requests(out_slow);
                assert!(app
                    .present_output_at_for_test(out_fast, next_fast + Duration::from_micros(500))
                    .is_some());
                assert_eq!(
                    app.screens.redraw_requests(out_slow),
                    req_slow_before,
                    "120 Hz dock step must coalesce onto Active 60 Hz DisplayLink with zero mid-interval redraw"
                );
                next_fast += interval_120;
                if !app.dock.is_scroll_animating() {
                    settled_on_fast = true;
                    req_slow_at_settle = req_slow_before;
                    break;
                }
            } else {
                let ts_slow = next_slow.duration_since(origin).as_secs_f64();
                assert!(
                    app.handle_output_vsync_at(out_slow, ts_slow, 1.0 / 60.0, next_slow),
                    "60 Hz out_slow must draw while dock scroll is animating"
                );
                assert!(app
                    .present_output_at_for_test(out_slow, next_slow + Duration::from_micros(500))
                    .is_some());
                slow_last_drawn_px = app.dock.hidden_scroll_px();
                next_slow += interval_60;
            }
        }
        assert!(
            settled_on_fast,
            "dock scroll must settle on 120 Hz out_fast between 60 Hz ticks"
        );
        let final_scroll_px = app.dock.hidden_scroll_px();
        assert!(
            final_scroll_px > slow_last_drawn_px,
            "dock scroll must have moved past out_slow's last painted offset ({slow_last_drawn_px} -> {final_scroll_px})"
        );
        assert!(
            !app.output_has_pending_animation(out_slow, next_slow),
            "dock scroll is already settled before out_slow's next 60 Hz VSync"
        );
        let st_slow_before = app.screens.sync_state(out_slow).unwrap();
        assert_eq!(st_slow_before.dl_state, DisplayLinkState::Active);
        assert!(
            st_slow_before.dl_dirty,
            "120 Hz settle step must mark 60 Hz sibling dl_dirty so it paints the final settled dock offset"
        );
        assert_eq!(app.screens.redraw_requests(out_slow), req_slow_at_settle);

        // Next 60 Hz VSync on out_slow MUST consume dl_dirty and draw the final settled frame
        // instead of pausing Active -> Idle prematurely!
        let ts_slow_final = next_slow.duration_since(origin).as_secs_f64();
        assert!(
            app.handle_output_vsync_at(out_slow, ts_slow_final, 1.0 / 60.0, next_slow),
            "60 Hz out_slow must draw the final settled dock scroll frame on its next VSync"
        );
        assert_eq!(
            app.screens.redraw_requests(out_slow),
            req_slow_at_settle + 1
        );
        assert!(app
            .present_output_at_for_test(out_slow, next_slow + Duration::from_micros(500))
            .is_some());
        assert_eq!(app.dock.hidden_scroll_px(), final_scroll_px);

        // The following 60 Hz VSync (!dl_dirty && !output_animating) pauses out_slow cleanly (0 Hz).
        let next_slow_idle = next_slow + interval_60;
        let ts_slow_idle = next_slow_idle.duration_since(origin).as_secs_f64();
        assert!(
            !app.handle_output_vsync_at(out_slow, ts_slow_idle, 1.0 / 60.0, next_slow_idle),
            "subsequent clean 60 Hz VSync must pause DisplayLink back to Idle (0 Hz)"
        );
        assert_eq!(
            app.screens.sync_state(out_slow).unwrap().dl_state,
            DisplayLinkState::Idle
        );
    }

    #[test]
    fn hidden_scene3d_workspace_switch_suspends_and_reveal_redraws() {
        let dir = crate::app::control::tests::private_dir("scene3d-vis-sync");
        let (mut app, out_a, ws_a1, _out_b, _ws_b1) = two_output_app(&dir.0);
        let ws_a2 = app
            .wm
            .create_workspace(out_a, "ws-a2")
            .expect("second workspace on out_a");

        let sid = app.alloc_surface_id();
        let tex = app.alloc_texture_id();
        let (scene, counts) =
            crate::providers::Scene3DProvider::new_spy_for_test(sid, tex, "Spy3D", (640, 480));
        app.register_provider_window_split(
            HostProvider::Scene3D(Box::new(scene)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register Scene3D window");

        let mut clock = Instant::now();
        let _ = app.tick_frame(clock);
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        let before_hide = *counts.lock().unwrap();
        assert!(
            before_hide.0 >= 1 && before_hide.1 >= 1,
            "visible Scene3D must tick and animate: {before_hide:?}"
        );

        // Switch away to ws_a2: Scene3D receives Visibility(false) and stops ticking/animating.
        app.wm.dispatch(WmAction::SwitchWorkspace(ws_a2));
        app.drain_wm_effects();
        if let Some(HostProvider::Scene3D(s)) = app.providers.get(&sid) {
            assert!(
                !s.is_visible(),
                "Scene3D on inactive workspace must be hidden"
            );
        }
        let at_hide = *counts.lock().unwrap();
        for _ in 0..4 {
            clock += Duration::from_millis(16);
            let _ = app.tick_frame(clock);
        }
        assert_eq!(
            *counts.lock().unwrap(),
            at_hide,
            "hidden Scene3D must not run tick/animate across subsequent frames"
        );

        // Switch back to ws_a1: Scene3D receives Visibility(true), resumes ticking, and marks redraw.
        app.screens.clear_redraw(out_a);
        app.wm.dispatch(WmAction::SwitchWorkspace(ws_a1));
        app.drain_wm_effects();
        if let Some(HostProvider::Scene3D(s)) = app.providers.get(&sid) {
            assert!(s.is_visible(), "revealed Scene3D must be visible again");
        }
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        let after_reveal = *counts.lock().unwrap();
        assert!(
            after_reveal.0 > at_hide.0 && after_reveal.1 > at_hide.1,
            "revealed Scene3D must resume tick/animate: before={at_hide:?} after={after_reveal:?}"
        );
        assert!(
            app.screens.needs_redraw(out_a),
            "revealed Scene3D commit must mark owning output for redraw"
        );
    }

    #[test]
    fn multi_output_resize_isolates_dpi_and_window_move_updates_scale() {
        let dir = crate::app::control::tests::private_dir("multi-output-dpi");
        let (mut app, out_a, ws_a1, _out_b, ws_b1) = two_output_app(&dir.0);

        // Mount one Scene3D on Output A and one Scene3D on Output B.
        let sid_a = app.alloc_surface_id();
        let tex_a = app.alloc_texture_id();
        let (scene_a, _) =
            crate::providers::Scene3DProvider::new_spy_for_test(sid_a, tex_a, "SceneA", (640, 480));
        let (win_a, _) = app
            .register_provider_window_split(
                HostProvider::Scene3D(Box::new(scene_a)),
                Some(ws_a1),
                SplitPlacement::Default,
                true,
            )
            .expect("register SceneA on out_a");

        let sid_b = app.alloc_surface_id();
        let tex_b = app.alloc_texture_id();
        let (scene_b, _) =
            crate::providers::Scene3DProvider::new_spy_for_test(sid_b, tex_b, "SceneB", (640, 480));
        let _win_b = app
            .register_provider_window_split(
                HostProvider::Scene3D(Box::new(scene_b)),
                Some(ws_b1),
                SplitPlacement::Default,
                true,
            )
            .expect("register SceneB on out_b");

        let scale_of = |app: &StageApp, sid: SurfaceId| -> f32 {
            match app.providers.get(&sid) {
                Some(HostProvider::Scene3D(s)) => s.scale_factor(),
                _ => panic!("expected Scene3D provider for {sid:?}"),
            }
        };
        let desired_of = |app: &StageApp, sid: SurfaceId| -> (u32, u32) {
            match app.providers.get(&sid) {
                Some(HostProvider::Scene3D(s)) => s.desired_px(),
                _ => panic!("expected Scene3D provider for {sid:?}"),
            }
        };

        // 1. Resize Output A to 2.0x Retina (physical 2560x1600 -> logical 1280x800, scale-only
        //    branch with unchanged logical size): ONLY Provider A gets 2.0; Provider B stays 1.0!
        app.on_output_resized_for_test(out_a, (2560, 1600), Some(2.0));
        assert_eq!(scale_of(&app, sid_a), 2.0);
        assert_eq!(
            scale_of(&app, sid_b),
            1.0,
            "scale change on output A must NEVER overwrite provider scale on output B"
        );
        let desired_a_at_2x = desired_of(&app, sid_a);

        // 2. Full logical+scale resize on Output A (physical 2800x1800 @ 2.0x): Provider B still 1.0!
        app.on_output_resized_for_test(out_a, (2800, 1800), Some(2.0));
        assert_eq!(scale_of(&app, sid_a), 2.0);
        assert_eq!(
            scale_of(&app, sid_b),
            1.0,
            "full resize on output A must NEVER overwrite provider scale on output B"
        );

        // 3. Move Window A from Output A (2.0x) to Output B (1.0x): Provider A's scale updates to 1.0!
        app.wm.dispatch(WmAction::DropWindow {
            window: win_a,
            workspace: ws_b1,
            local_x: 100.0,
            local_y: 100.0,
        });
        app.drain_wm_effects();
        assert_eq!(
            scale_of(&app, sid_a),
            1.0,
            "moving window from 2x output A to 1x output B must update its provider scale to 1.0"
        );
        assert_eq!(scale_of(&app, sid_b), 1.0);
        assert!(
            desired_of(&app, sid_a).0 < desired_a_at_2x.0,
            "moving 2x Scene3D to 1x output must downscale desired_px"
        );

        // 4. Move Window A back to Output A (2.0x): Provider A's scale returns to 2.0!
        app.wm.dispatch(WmAction::DropWindow {
            window: win_a,
            workspace: ws_a1,
            local_x: 100.0,
            local_y: 100.0,
        });
        app.drain_wm_effects();
        assert_eq!(
            scale_of(&app, sid_a),
            2.0,
            "moving window back to 2x output A must restore its provider scale to 2.0"
        );
        assert_eq!(scale_of(&app, sid_b), 1.0);
    }

    #[test]
    fn update_meta_app_id_updates_wm_window_and_marks_output_for_desk_stream() {
        use std::os::unix::net::UnixStream;

        let dir = crate::app::control::tests::private_dir("update-meta-app-id");
        let (mut app, out_a, ws_a1, _out_b, _ws_b1) = two_output_app(&dir.0);

        let (ctrl_client, _ctrl_peer) = UnixStream::pair().expect("ctrl socket pair");
        let (data_client, _data_peer) = UnixStream::pair().expect("data socket pair");
        let sid = app.alloc_surface_id();
        let tex = app.alloc_texture_id();
        let media = crate::media::RemoteMediaProvider::from_split_streams(
            sid,
            tex,
            ctrl_client,
            data_client,
            Box::new(glyph_media::RawBgraCodec::new()),
            "media:peer/stage.desk.v1".to_owned(),
            Some("Remote Desk".to_owned()),
            Arc::new(|| {}),
        )
        .expect("create RemoteMediaProvider");
        let (win_id, _) = app
            .register_provider_window_split(
                HostProvider::RemoteMedia(Box::new(media)),
                Some(ws_a1),
                SplitPlacement::Default,
                true,
            )
            .expect("register RemoteMediaProvider window");

        assert_eq!(
            app.wm.windows[&win_id].app_id, "glyph.remote-media",
            "initial app_id starts as glyph.remote-media before Hello"
        );

        // Drain initial Register and clear redraw so we observe the Hello app_id update cleanly.
        let clock = Instant::now();
        let _ = app.tick_frame(clock);
        app.screens.clear_redraw(out_a);

        // Simulate PairedControlMsg::Hello promoting app_id -> "glyph.desk".
        if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
            m.inject_meta_app_id_for_test("glyph.desk".to_owned());
        }
        let _ = app.tick_frame(clock + Duration::from_millis(16));

        assert_eq!(
            app.wm.windows[&win_id].app_id, "glyph.desk",
            "UpdateMeta.app_id must update WmState::Window.app_id so stagectl tree and DockCacheKey stay in sync"
        );
        assert!(
            app.screens.needs_redraw(out_a),
            "app_id promotion on shown window must mark owning output dirty for titlebar/dock redraw"
        );
    }
}
