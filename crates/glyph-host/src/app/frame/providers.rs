//! Per-output provider state reconciliation, remote stream/scene draining, metadata damage
//! routing, pending latency clearing, and provider polling.

use glyph_wm::{OutputId, SurfaceId, WindowId, WmAction};
use winit::event_loop::ActiveEventLoop;

use crate::app::{terminals, CompositorMessage, Duration, StageApp, SurfaceMessage};
use crate::providers::HostProvider;

/// Outcome of draining all off-thread remote stream/media/scene mailboxes on one tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct RemoteStreamDrainOutcome {
    pub(in crate::app) changed: bool,
    pub(in crate::app) hovered_cursors_refreshed: usize,
}

/// Per-output visibility, pacing rate, and DPI scale snapshot used during single-pass
/// [`StageApp::sync_provider_output_state`] reconciliation.
#[derive(Clone, Copy)]
struct OutputSyncSnapshot {
    output_id: OutputId,
    renderable: bool,
    pace_hz: u16,
    scale_factor: f32,
}

/// Dock `GROUPS` visibility properties for a window's provider when routing
/// `SurfaceMessage::UpdateMeta` damage across outputs.
#[derive(Clone, Copy)]
struct TerminalDockMetaVisibility {
    is_terminal: bool,
    group_row_uses_win_title: bool,
    group_row_shows_urgent: bool,
}

/// Which metadata fields of a window changed during `SurfaceMessage::UpdateMeta`.
#[derive(Clone, Copy, Default)]
struct WindowMetaChange {
    title: bool,
    app_id: bool,
    urgent: bool,
    constraints: bool,
}

impl WindowMetaChange {
    const fn any(self) -> bool {
        self.title || self.app_id || self.urgent || self.constraints
    }
}

impl StageApp {
    /// The `OutputId` hosting `win_id`, if it currently lives on a workspace.
    pub(in crate::app) fn output_of_window(&self, win_id: WindowId) -> Option<OutputId> {
        let ws_id = self.wm.window_workspace.get(&win_id)?;
        self.wm.workspaces.get(ws_id).map(|ws| ws.output)
    }

    /// The `OutputId` currently showing `surface` (`WmState::window_shown`), or `None` if hidden
    /// (inactive workspace or inactive tab) or unmapped.
    pub(in crate::app) fn shown_output_of_surface(&self, surface: SurfaceId) -> Option<OutputId> {
        let &win_id = self.wm.surface_window.get(&surface)?;
        if !self.wm.window_shown(win_id) {
            return None;
        }
        self.output_of_window(win_id)
    }

    /// Convert a display refresh interval into a clamped Protocol `1.15` token-bucket rate
    /// (`1..=1000` Hz, defaulting to `60` Hz for zero/non-finite intervals).
    pub(in crate::app) fn pace_hz_for_interval(refresh_interval: Duration) -> u16 {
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
    pub(in crate::app) fn output_pace_hz(&self, output_id: OutputId) -> u16 {
        Self::pace_hz_for_interval(self.screens.output_refresh_interval(output_id))
    }

    /// Initial or target Protocol `1.15` cell-pacing rate (`1..=1000` Hz) for `surface`,
    /// resolved from its owning output (falling back to the active output or `DEFAULT_PACE_HZ`).
    pub(in crate::app) fn pace_hz_for_surface(&self, surface: SurfaceId) -> u16 {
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
    pub(in crate::app) fn sync_provider_output_state(&mut self) {
        let output_ids: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
        let output_states: Vec<OutputSyncSnapshot> = output_ids
            .into_iter()
            .map(|output_id| {
                let renderable = self.screens.is_output_renderable(output_id);
                let pace_hz =
                    Self::pace_hz_for_interval(self.screens.output_refresh_interval(output_id));
                let scale_factor = self
                    .screens
                    .get(output_id)
                    .map(|s| s.scale_factor)
                    .or_else(|| self.wm.outputs.get(&output_id).map(|o| o.scale_factor))
                    .unwrap_or(1.0)
                    .max(0.25);
                OutputSyncSnapshot {
                    output_id,
                    renderable,
                    pace_hz,
                    scale_factor,
                }
            })
            .collect();

        for (&sid, provider) in &mut self.providers {
            let win_id = self.wm.surface_window.get(&sid).copied();
            let owner_out = win_id
                .and_then(|wid| self.wm.window_workspace.get(&wid))
                .and_then(|ws_id| self.wm.workspaces.get(ws_id))
                .map(|ws| ws.output);
            let out_state = owner_out.and_then(|out_id| {
                output_states
                    .iter()
                    .find(|snap| snap.output_id == out_id)
                    .copied()
            });
            let is_shown = win_id.is_some_and(|wid| self.wm.window_shown(wid));
            let visible = is_shown && out_state.is_some_and(|snap| snap.renderable);

            let p = provider.as_provider_mut();
            p.handle_message(CompositorMessage::Visibility {
                surface: sid,
                visible,
            });
            if let Some(snap) = out_state {
                p.set_target_pace_hz(snap.pace_hz);
                p.set_scale_factor(snap.scale_factor);
            }
        }
    }

    /// Headless-test wrapper around [`Self::drain_remote_stream_events_with_event_loop`].
    #[cfg(test)]
    pub(in crate::app) fn drain_remote_stream_events(&mut self) -> bool {
        self.drain_remote_stream_events_with_event_loop(None)
            .changed
    }

    /// Variant of [`Self::drain_remote_stream_events`] carrying `event_loop` so newly arrived
    /// remote cursor shapes apply immediately on the hovered output without waiting for the next
    /// `CursorMoved` event.
    pub(in crate::app) fn drain_remote_stream_events_with_event_loop(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
    ) -> RemoteStreamDrainOutcome {
        let mut any = false;
        let mut sibling_spawns: Vec<(String, crate::media::DeskMonitorSpec)> = Vec::new();
        let mut ended: Vec<(&'static str, String)> = Vec::new();
        let mut cursor_changed: Vec<SurfaceId> = Vec::new();
        let mut clipboard_writes: Vec<(SurfaceId, String, bool)> = Vec::new();
        let mut overlay_dirty: Vec<SurfaceId> = Vec::new();
        let mut gpu_unregister: Vec<SurfaceId> = Vec::new();
        let mut dirty_media_ui: Vec<SurfaceId> = Vec::new();
        for (&sid, provider) in &mut self.providers {
            match provider {
                HostProvider::RemoteStream(remote) => {
                    any |= remote.drain_client_events();
                    if remote.take_cursor_dirty() {
                        cursor_changed.push(sid);
                    }
                    if let Some((text, primary)) = remote.take_pending_clipboard() {
                        clipboard_writes.push((sid, text, primary));
                    }
                    if remote.take_overlay_visual_dirty() {
                        overlay_dirty.push(sid);
                    }
                }
                HostProvider::RemoteMedia(media) => {
                    any |= media.drain_mailbox();
                    if media.take_cursor_shape_dirty() {
                        cursor_changed.push(sid);
                    }
                    if media.take_needs_gpu_unregister() {
                        gpu_unregister.push(sid);
                    }
                    if media.is_ui_dirty() {
                        dirty_media_ui.push(sid);
                    }
                    // Only honor `DeskMonitors` sibling-pane announcements from `desk://` streams
                    // (`D15`), never arbitrary non-desk `media://` streams.
                    let is_desk = crate::app::capture::is_desk_media_provider(media);
                    if let Some(reason) = media.take_close_reason() {
                        let tag = crate::app::remote_stream::media_error_tag(
                            media.label(),
                            media.app_id(),
                        );
                        ended.push((tag, format!("{} closed: {reason}", media.label())));
                    }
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
        if any || !cursor_changed.is_empty() || !ended.is_empty() {
            self.sync_capture_state();
        }
        if !gpu_unregister.is_empty() {
            for sid in gpu_unregister {
                if let Some(provider) = self.providers.get_mut(&sid) {
                    self.gpu_retirer.extend(provider.take_retired_gpu_tokens());
                    if let Some(comp) = self.compositor.as_mut() {
                        provider.unregister_gpu(comp);
                    }
                }
                if let Some(oid) = self.shown_output_of_surface(sid) {
                    let hovering_other_live_media = matches!(
                        self.pointer_router.hovered(),
                        Some(crate::input::HoverOwner::WindowSurface(_, hsid))
                            if hsid != sid
                                && matches!(
                                    self.providers.get(&hsid),
                                    Some(HostProvider::RemoteMedia(m)) if m.is_open()
                                )
                    );
                    if !hovering_other_live_media
                        && self
                            .outputs
                            .get(&oid)
                            .is_some_and(|o| o.custom_cursor_hash.is_some() || o.cursor_hidden)
                    {
                        self.set_output_cursor(oid, winit::window::CursorIcon::Default);
                    }
                }
                self.mark_surface_output_if_shown(sid);
            }
            self.schedule_pending_gpu_releases();
        }
        for sid in dirty_media_ui {
            self.mark_surface_output_if_shown(sid);
        }
        for sid in overlay_dirty {
            self.mark_surface_output_if_shown(sid);
        }
        for (sid, text, primary) in clipboard_writes {
            let _ = self.apply_pane_clipboard_write(sid, text, primary);
        }
        let mut hovered_cursors_refreshed = 0;
        for sid in cursor_changed {
            if self.refresh_hovered_pane_cursor(event_loop, sid) {
                hovered_cursors_refreshed += 1;
            }
        }
        // Record the failure in diagnostics and logs as well as the in-place disconnected card.
        for (tag, message) in ended {
            log::warn!("glyph-host: {message}");
            self.record_diagnostic_error("desk", tag, message);
        }
        if self.drain_remote_media_actions() {
            any = true;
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
        self.poll_desk_rf_canary_abr(self.last_tick);
        RemoteStreamDrainOutcome {
            changed: any,
            hovered_cursors_refreshed,
        }
    }

    /// Clear pending `key_to_present` / `cells_to_present` latency stamps on every terminal
    /// belonging to `output_id` (called when `output_id` becomes occluded, resizes to `0x0`, or
    /// enters acquire-hold so a commit that landed before hiding never records hidden duration
    /// upon reveal).
    pub(in crate::app) fn clear_pending_latencies_for_output(&mut self, output_id: OutputId) {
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
    pub(in crate::app) fn clear_pending_latencies_for_hidden_on_output(
        &mut self,
        output_id: OutputId,
    ) {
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
    pub(in crate::app) fn mark_surface_output_if_shown(&mut self, surface: SurfaceId) -> bool {
        let Some(output_id) = self.shown_output_of_surface(surface) else {
            return false;
        };
        self.screens.mark_redraw(output_id);
        self.screens.needs_redraw(output_id)
    }

    /// Whether `output_id` currently displays an expanded Dock sidebar (the collapsed edge
    /// pull-tab renders only `has_notice`, never window titles, urgency, or lists).
    pub(in crate::app) fn output_has_expanded_dock(&self, output_id: OutputId) -> bool {
        if self.dock_config_for(output_id).collapsed {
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
        if !self.dock_config_for(output_id).minimap_visible {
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

    /// Whether the dock `GROUPS` machine section hosting `target` is currently folded on
    /// `output_id`.
    fn terminal_machine_collapsed(
        &self,
        output_id: OutputId,
        target: &term_session::Target,
    ) -> bool {
        match target {
            term_session::Target::BusStream { host, .. } => {
                self.is_machine_collapsed_for(Some(output_id), host)
            }
            _ => {
                let local_name = self
                    .local_host_name()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "local".to_owned());
                self.is_machine_collapsed_for(Some(output_id), &local_name)
            }
        }
    }

    /// Open terminal rows appear in `GROUPS` on every expanded Workspace dock unless their
    /// machine section is collapsed; their displayed title reads `win.title` only when not
    /// listed in `terms.snapshot` (otherwise `TermInfo.label`/`title`), while `urgent` always
    /// highlights the row border/bar.
    fn terminal_dock_meta_visibility(
        &self,
        output_id: OutputId,
        surface: SurfaceId,
    ) -> TerminalDockMetaVisibility {
        match self.providers.get(&surface) {
            Some(HostProvider::Terminal(term)) => {
                let machine_open = !self.terminal_machine_collapsed(output_id, term.target());
                let listed_in_snapshot = self
                    .terms
                    .terminals_of(term.target())
                    .iter()
                    .any(|info| info.id == term.id());
                TerminalDockMetaVisibility {
                    is_terminal: true,
                    group_row_uses_win_title: machine_open && !listed_in_snapshot,
                    group_row_shows_urgent: machine_open,
                }
            }
            _ => TerminalDockMetaVisibility {
                is_terminal: false,
                group_row_uses_win_title: false,
                group_row_shows_urgent: false,
            },
        }
    }

    /// Mark ONLY the output(s) that actually display a window's updated metadata (`title`,
    /// `urgent`, or `constraints`), never waking unrelated outputs while never dropping a real
    /// titlebar, tab-strip, minimap, or dock update.
    pub(in crate::app) fn mark_outputs_for_window_meta(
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
        // Active tab and Z-stack titlebars display sibling labels and urgent indicators, so a
        // title or urgency change on a hidden sibling must redraw its owning output whenever a
        // sibling is shown there.
        let sibling_shown = self
            .wm
            .tab_siblings(win_id)
            .into_iter()
            .chain(self.wm.z_stack_siblings(win_id))
            .any(|sib| sib != win_id && self.wm.window_shown(sib));
        let tab_title_shown = (title_changed || urgent_changed) && (win_shown || sibling_shown);
        let is_focused = self.wm.seat.keyboard_focus == Some(win_id);
        let all_outputs: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
        let mut marked_any = false;
        for out_id in all_outputs {
            let is_owner = owner_out == Some(out_id);
            let expanded_dock = self.output_has_expanded_dock(out_id);
            let term_dock = self.terminal_dock_meta_visibility(out_id, surface);

            let shown_on_owner = is_owner
                && (tab_title_shown || (win_shown && (urgent_changed || constraints_changed)));
            let shown_in_minimap =
                is_owner && urgent_changed && self.output_has_visible_minimap(out_id);
            let shown_in_dock_footer = expanded_dock && title_changed && is_focused;
            let shown_in_dock_workspace = expanded_dock
                && ((is_owner && urgent_changed)
                    || (is_owner && !term_dock.is_terminal && (title_changed || urgent_changed))
                    || (term_dock.is_terminal
                        && ((title_changed && term_dock.group_row_uses_win_title)
                            || (urgent_changed && term_dock.group_row_shows_urgent))));

            if shown_on_owner || shown_in_minimap || shown_in_dock_footer || shown_in_dock_workspace
            {
                self.screens.mark_redraw(out_id);
                marked_any |= self.screens.needs_redraw(out_id);
            }
        }
        marked_any
    }

    /// Pump and poll EVERY provider (never gating out any session when woken). Returns `true`
    /// when any surface state changed.
    pub(in crate::app) fn poll_providers(&mut self, dt_secs: f32) -> bool {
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
                        let changes = if let Some(win) = self.wm.windows.get_mut(&win_id) {
                            let c = WindowMetaChange {
                                title: title.as_ref().is_some_and(|t| *t != win.title),
                                app_id: app_id.as_ref().is_some_and(|a| *a != win.app_id),
                                urgent: urgent.is_some_and(|u| u != win.flags.urgent),
                                constraints: constraints.is_some_and(|c| c != win.constraints),
                            };
                            if let Some(t) = title {
                                win.title = t;
                            }
                            if let Some(a) = app_id {
                                win.app_id = a;
                            }
                            if let Some(u) = urgent {
                                win.flags.urgent = u;
                            }
                            c
                        } else {
                            WindowMetaChange::default()
                        };
                        if changes.constraints {
                            if let Some(c) = constraints {
                                self.wm.set_window_constraints(win_id, c);
                            }
                        }
                        if changes.title || changes.app_id {
                            self.palette_live_dirty = true;
                        }
                        if changes.any() {
                            any_changed |= self.mark_outputs_for_window_meta(
                                win_id,
                                surface,
                                changes.title || changes.app_id,
                                changes.urgent,
                                changes.constraints,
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
            self.unregister_provider_surface(sid);
        }
        if had_unregistered {
            self.sync_desk_audio_sessions();
        }
        self.schedule_pending_gpu_releases();
        if self.drain_terminal_side_effects() {
            any_changed = true;
        }
        if self.drain_agent_chat_commands() {
            any_changed = true;
        }
        if hovered_surface_committed {
            self.refresh_hovered_terminal_link_from_cursor();
        }

        any_changed
    }

    pub(in crate::app) fn unregister_provider_surface(&mut self, sid: SurfaceId) {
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
        self.palette_live_dirty = true;
    }
}
