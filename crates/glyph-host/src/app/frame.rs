//! The per-frame tick: poll providers (`providers`), apply WM effects and camera framing
//! (`effects`), animate outputs and handle hardware VSync (`animate`), and schedule the next
//! event-loop turn.

mod animate;
mod effects;
mod providers;
#[cfg(test)]
mod tests_animation;
#[cfg(test)]
mod tests_damage;
#[cfg(test)]
mod tests_pacer;

use std::sync::atomic::Ordering;

use super::{ActiveEventLoop, ControlFlow, Duration, Instant, StageApp};
use crate::clipboard::HostClipboard;
use crate::providers::HostProvider;

#[cfg(test)]
pub(super) use self::effects::coalesce_and_order_wm_effects;

/// Outcome of the pre-provider tick prelude (fleet sync, clipboard, live-tree edits, watchers).
#[derive(Clone, Copy)]
struct TickPreludeOutcome {
    fleet_dirty: bool,
    clipboard_reads_dirty: bool,
    watchers_dirty: bool,
    should_exit: bool,
}

/// Outcome of pumping all surface providers and syncing terminals during a frame tick.
#[derive(Clone, Copy)]
struct ProviderPumpOutcome {
    providers_damaged: bool,
    repo_loads_dirty: bool,
    terminals_dirty: bool,
}

/// Aggregated dirtiness and event flags accumulated across a single [`StageApp::tick_frame`] turn
/// to decide global redraws and idle-wake telemetry.
#[derive(Clone, Copy)]
struct TickDirtyFlags {
    had_window_event: bool,
    fleet_dirty: bool,
    clipboard_reads_dirty: bool,
    watchers_dirty: bool,
    ctrl_handled: bool,
    ctrl_mutated: bool,
    providers_damaged: bool,
    repo_loads_dirty: bool,
    terminals_dirty: bool,
    live_phase_dirty: bool,
    offscreen_rendered: bool,
    kill_expired: bool,
    autosave_ran: bool,
}

impl TickDirtyFlags {
    /// Only genuine global event dirt marks every output. Per-output commits, metadata updates,
    /// offscreen renders, and animations have already scheduled their exact owning output(s).
    const fn global_event_redraw(self) -> bool {
        self.clipboard_reads_dirty
            || self.fleet_dirty
            || self.watchers_dirty
            || self.terminals_dirty
            || self.live_phase_dirty
            || self.kill_expired
    }

    const fn any_redraw_scheduled(
        self,
        global_event_redraw: bool,
        any_output_animating: bool,
        released_gated: bool,
        any_needs_redraw: bool,
    ) -> bool {
        global_event_redraw
            || any_output_animating
            || released_gated
            || any_needs_redraw
            || self.providers_damaged
            || self.offscreen_rendered
            || self.repo_loads_dirty
    }

    const fn only_readonly_control(self, any_redraw_scheduled: bool) -> bool {
        self.ctrl_handled
            && !self.ctrl_mutated
            && !self.had_window_event
            && !any_redraw_scheduled
            && !self.autosave_ran
    }
}

impl StageApp {
    pub(super) fn tick_and_schedule(&mut self, event_loop: &ActiveEventLoop) {
        let (flow, should_exit) = self.tick_frame_with_event_loop(Instant::now(), event_loop);
        if should_exit {
            // Leave through the normal exit, which saves the layout; `run_stage` restarts.
            event_loop.exit();
        }
        event_loop.set_control_flow(flow);
    }

    fn tick_frame_with_event_loop(
        &mut self,
        now: Instant,
        event_loop: &ActiveEventLoop,
    ) -> (ControlFlow, bool) {
        self.screens.set_tick_now(Some(now));
        let res = self.tick_frame_inner(now, None, Some(event_loop));
        self.screens.set_tick_now(None);
        res
    }

    /// Execute one per-frame tick at `now`, returning `(ControlFlow, should_exit)`.
    /// Separated from `ActiveEventLoop` so headless tests drive the exact production tick path.
    #[cfg(test)]
    pub(super) fn tick_frame(&mut self, now: Instant) -> (ControlFlow, bool) {
        self.screens.set_tick_now(Some(now));
        let res = self.tick_frame_inner(now, None, None);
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
        let res = self.tick_frame_inner(now, Some(gpu), None);
        self.screens.set_tick_now(None);
        res
    }

    fn tick_frame_inner(
        &mut self,
        now: Instant,
        override_gpu: Option<&glyph_gpu::gpu::GpuContext>,
        event_loop: Option<&ActiveEventLoop>,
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

        let prelude = self.run_tick_prelude(override_gpu);
        // Run `drain_control_requests` BEFORE recording this turn's wake so read-only `Inspect`
        // queries on an idle compositor honestly observe `wake_hz == 0.0` rather than counting
        // their own probe wakeup.
        let (ctrl_handled, ctrl_mutated) = self.drain_control_requests(event_loop);
        if ctrl_mutated {
            self.sync_macos_option_as_alt();
        }

        let providers_t0 = Instant::now();
        let pump = self.pump_tick_providers(dt, override_gpu, event_loop);
        let live_phase_dirty = self.run_tick_live_hooks(dt);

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

        let any_output_animating =
            self.schedule_tick_animations(now, kill_arm_active, atlas_pending);

        let providers_ms = providers_t0.elapsed().as_secs_f64() * 1000.0;
        let tick_ms = (tick_t0.elapsed().as_secs_f64() * 1000.0 - providers_ms).max(0.0);
        self.last_tick_phase_ms = tick_ms;
        self.last_providers_phase_ms = providers_ms;

        let dirty = TickDirtyFlags {
            had_window_event,
            fleet_dirty: prelude.fleet_dirty,
            clipboard_reads_dirty: prelude.clipboard_reads_dirty,
            watchers_dirty: prelude.watchers_dirty,
            ctrl_handled,
            ctrl_mutated,
            providers_damaged: pump.providers_damaged,
            repo_loads_dirty: pump.repo_loads_dirty,
            terminals_dirty: pump.terminals_dirty,
            live_phase_dirty,
            offscreen_rendered,
            kill_expired,
            autosave_ran,
        };
        let global_event_redraw = dirty.global_event_redraw();
        if global_event_redraw {
            self.screens.mark_redraw_all();
        }
        let released_gated = self.screens.release_due_redraws(now);
        let gated_now = self.screens.take_gated_redraws();
        if gated_now > 0 {
            self.metrics.record_gated_redraws(gated_now);
        }

        let any_redraw_scheduled = dirty.any_redraw_scheduled(
            global_event_redraw,
            any_output_animating,
            released_gated,
            self.screens.any_needs_redraw(),
        );
        if !dirty.only_readonly_control(any_redraw_scheduled) {
            self.metrics.record_wake(now);
        }

        let will_animate = any_output_animating
            || atlas_pending
            || kill_window_animating
            || self.live_wants_tick();
        self.prev_control_flow_poll = will_animate;

        let wait_deadline = self.compute_tick_wait_deadline(now, atlas_pending);
        let flow = decide_control_flow(now, self.gpu_retirer.in_flight_count(), wait_deadline);
        (flow, prelude.should_exit)
    }

    fn run_tick_prelude(
        &mut self,
        override_gpu: Option<&glyph_gpu::gpu::GpuContext>,
    ) -> TickPreludeOutcome {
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
            let _ = self.sync_agent_chat_statuses();
            let _ = self.sync_auto_attach_agent_chats();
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
        TickPreludeOutcome {
            fleet_dirty,
            clipboard_reads_dirty,
            watchers_dirty,
            should_exit,
        }
    }

    fn pump_tick_providers(
        &mut self,
        dt: f32,
        override_gpu: Option<&glyph_gpu::gpu::GpuContext>,
        event_loop: Option<&ActiveEventLoop>,
    ) -> ProviderPumpOutcome {
        let _wayland_events = self.drain_wayland_events();
        let _ring_events = self.drain_frame_ring_events();
        let _remote_events = self.drain_remote_stream_events_with_event_loop(event_loop);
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
        let repo_loads_dirty = self.drain_pending_repo_loads();
        self.drain_wm_effects();
        let (terminals_dirty, attached_any) = self.sync_terminals_with_attached();
        if attached_any {
            // Pump any newly-attached session on the same tick so pre-attach `has_news` is
            // cleared (no missed wake) and the first drawn frame shows its live screen.
            providers_damaged |= self.poll_providers(0.0);
            self.drain_wm_effects();
            let _ = self.sync_auto_attach_agent_chats();
        }
        // Idempotent safety reconciliation for visibility, per-output `pace_hz`, and per-output
        // display DPI `scale_factor`: zero RPCs when unchanged.
        self.sync_provider_output_state();
        ProviderPumpOutcome {
            providers_damaged,
            repo_loads_dirty,
            terminals_dirty,
        }
    }

    /// Phase 1 & 2: Resident-program `on_tick` + deferred render-phase effects -> immediate
    /// bounded micro-drain reconcile (cap = 3 passes).
    fn run_tick_live_hooks(&mut self, dt: f32) -> bool {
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
        live_phase_dirty
    }

    /// Animation target sync & per-output `OutputSync` scheduling.
    ///
    /// When `anim.enabled == true`, animated visual poses are stepped at render time right
    /// before `render_output(output_id)` (never here in `AboutToWait` right after the previous
    /// present!). When `anim.enabled == false`, targets snap immediately with zero `dt`.
    fn schedule_tick_animations(
        &mut self,
        now: Instant,
        kill_arm_active: bool,
        atlas_pending: bool,
    ) -> bool {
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
                let cue = self.step_empty_cue_for_output(out_id, 0.0, false);
                if cue.changed {
                    let _ = self.screens.mark_redraw_at(out_id, now);
                }
                if self.snap_open_overlay_scrolls_on(out_id) {
                    let _ = self.screens.mark_redraw_at(out_id, now);
                }
                if self
                    .dock_for_mut(out_id)
                    .is_some_and(crate::dock::DockController::snap_all_animations)
                {
                    let _ = self.screens.mark_redraw_at(out_id, now);
                }
                if let Some(out) = self.outputs.get_mut(&out_id) {
                    out.last_anim_step = None;
                }
            }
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
        }
        any_output_animating
    }

    /// `WaylandFrame` and `DisplayLink` NEVER use `ControlFlow::WaitUntil` for animation
    /// pacing — only deferred `TimerPaced` slots, autosave, kill-arm, GPU release callbacks,
    /// and atlas-rebuild cooldown/retry timers fold into `WaitUntil`.
    fn compute_tick_wait_deadline(&self, now: Instant, atlas_pending: bool) -> Option<Instant> {
        let timer_deadline = self.screens.next_timer_deadline();
        let atlas_retry_deadline = (atlas_pending
            && timer_deadline.is_none()
            && !self.screens.any_hardware_vsync_renderable_output())
        .then(|| now + self.screens.min_frame_interval());
        let kill_arm_deadline = self
            .kill_arm
            .next_deadline()
            .map(|d| (now + Duration::from_millis(33)).min(d));
        [
            self.autosave.next_deadline(),
            kill_arm_deadline,
            self.atlas_rebuild_deadline(now),
            atlas_retry_deadline,
            timer_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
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
