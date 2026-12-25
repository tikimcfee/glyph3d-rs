//! Per-output redraw scheduling, VSync/pacing dispatch, occlusion/acquire-hold coordination,
//! and headless test draw-state hooks on [`ScreenSet`].

use std::time::{Duration, Instant};

use glyph_wm::OutputId;

use super::draw_state::{log_acquire_event, AcquireHoldCause, OutputDrawState};
use super::screen_set::ScreenSet;
#[cfg(test)]
use super::OutputSyncState;
use super::{OutputSyncMode, RedrawSchedule};

impl ScreenSet {
    /// Whether `output_id` is currently renderable (not occluded, not acquire-held, and non-zero
    /// size).
    #[must_use]
    pub fn is_output_renderable(&mut self, output_id: OutputId) -> bool {
        self.sync_inner_size(output_id);
        self.draw_states
            .get(&output_id)
            .is_some_and(OutputDrawState::is_renderable)
    }

    /// Whether any tracked output is currently renderable (not occluded, not acquire-held, and
    /// non-zero size).
    #[must_use]
    pub fn any_renderable_output(&mut self) -> bool {
        let ids: Vec<OutputId> = self.draw_states.keys().copied().collect();
        ids.into_iter().any(|id| self.is_output_renderable(id))
    }

    /// Whether any currently renderable output uses hardware VSync (`WaylandFrame` or
    /// `DisplayLink`) rather than a software `TimerPaced` slot.
    #[must_use]
    pub fn any_hardware_vsync_renderable_output(&self) -> bool {
        self.draw_states.values().any(|s| {
            s.is_renderable()
                && matches!(
                    s.sync.mode,
                    OutputSyncMode::WaylandFrame | OutputSyncMode::DisplayLink
                )
        })
    }

    /// Discrete user input targeted at `output_id`: if that output is held after an acquire
    /// give-up (and is neither occluded nor `0x0`), arm one recovery retry and call
    /// `window.request_redraw()`. No-op when `output_id` is not held.
    pub fn note_output_input_activity(&mut self, output_id: OutputId) -> bool {
        self.sync_inner_size(output_id);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return false;
        };
        let (redraw, event) = state.request_acquire_recovery_retry("input", false);
        if let Some(ev) = event {
            log_acquire_event(output_id, ev);
        }
        if redraw {
            if let Some(screen) = self.screens.get(&output_id) {
                screen.window.request_redraw();
            }
            true
        } else {
            false
        }
    }

    /// Schedule an event-driven redraw on `output_id` at the current clock through
    /// [`crate::output_sync::OutputSyncState`].
    pub fn mark_redraw(&mut self, output_id: OutputId) {
        let now = self.current_now();
        let _ = self.mark_redraw_at(output_id, now);
    }

    /// Schedule an event-driven redraw on `output_id` at an explicit `now` timestamp.
    pub fn mark_redraw_at(&mut self, output_id: OutputId, now: Instant) -> RedrawSchedule {
        self.sync_inner_size(output_id);
        let media_now = self.media_time_for(now);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return RedrawSchedule::Skip;
        };
        let (schedule, eff) = state.mark_redraw_at(now, media_now);
        self.apply_sync_effect(output_id, eff);
        schedule
    }

    /// Schedule an animation redraw on `output_id` at `now` unified with
    /// [`crate::output_sync::OutputSyncState`].
    pub fn mark_animating_at(&mut self, output_id: OutputId, now: Instant) {
        self.sync_inner_size(output_id);
        let media_now = self.media_time_for(now);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return;
        };
        let eff = state.mark_animating_at(now, media_now);
        self.apply_sync_effect(output_id, eff);
    }

    /// Handle a hardware VSync callback (`HostUserEvent::Vsync`) for `output_id`.
    /// Updates cached `refresh_interval` from `duration` and requests a redraw or pauses the
    /// display link according to [`crate::output_sync::OutputSyncState::on_vsync`]. Returns
    /// `true` if a redraw was requested.
    pub fn on_output_vsync(
        &mut self,
        output_id: OutputId,
        timestamp: f64,
        duration: f64,
        output_animating: bool,
    ) -> bool {
        self.sync_inner_size(output_id);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return false;
        };
        let eff = state.on_vsync(timestamp, duration, output_animating);
        self.apply_sync_effect(output_id, eff);
        eff.request_redraw
    }

    /// Schedule an event-driven redraw on every open output through
    /// [`crate::output_sync::OutputSyncState`].
    pub fn mark_redraw_all(&mut self) {
        let now = self.current_now();
        let ids: Vec<OutputId> = self.draw_states.keys().copied().collect();
        for id in ids {
            let _ = self.mark_redraw_at(id, now);
        }
    }

    /// Schedule an unpaced immediate redraw on `output_id`, bypassing pacing (un-occlusion,
    /// resize/reconfigure, acquire recovery retries).
    pub fn mark_redraw_unpaced(&mut self, output_id: OutputId) {
        self.sync_inner_size(output_id);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return;
        };
        if state.mark_redraw_unpaced() {
            if let Some(screen) = self.screens.get(&output_id) {
                screen.window.request_redraw();
            }
        } else {
            self.sync_output_display_link(output_id);
        }
    }

    /// Advance or anchor `output_id`'s `TimerPaced` slot right after `get_current_texture()`
    /// succeeded at `acquire_end` after blocking for `acquire_duration`.
    pub fn note_output_acquire_completed(
        &mut self,
        output_id: OutputId,
        acquire_end: Instant,
        acquire_duration: Duration,
    ) {
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.note_acquire_completed_at(acquire_end, acquire_duration);
        }
    }

    /// Release any deferred `TimerPaced` redraws whose `next_slot <= now`, re-checking
    /// renderability (occluded, `0x0`, acquire-held) and calling `window.request_redraw()`.
    /// Returns `true` if at least one output was released.
    pub fn release_due_redraws(&mut self, now: Instant) -> bool {
        let ids: Vec<OutputId> = self.draw_states.keys().copied().collect();
        let mut released_any = false;
        for id in ids {
            self.sync_inner_size(id);
            let should_request = self
                .draw_states
                .get_mut(&id)
                .is_some_and(|s| s.release_due_redraw_at(now));
            if should_request {
                if let Some(screen) = self.screens.get(&id) {
                    screen.window.request_redraw();
                }
                released_any = true;
            }
        }
        released_any
    }

    /// Earliest remaining `TimerPaced` deadline across all deferred outputs, folded into
    /// `ControlFlow::WaitUntil`. Always `None` for `WaylandFrame` and `DisplayLink` outputs.
    #[must_use]
    pub fn next_timer_deadline(&self) -> Option<Instant> {
        self.draw_states
            .values()
            .filter_map(OutputDrawState::deferred_redraw_deadline)
            .min()
    }

    /// Drain the total count of event-driven redraws deferred across all outputs since last drain.
    pub fn take_gated_redraws(&mut self) -> u64 {
        self.draw_states
            .values_mut()
            .map(OutputDrawState::take_gated_redraws)
            .sum()
    }

    /// Update per-output occlusion (`WindowEvent::Occluded`). Pauses any active `DisplayLink` and
    /// clears `needs_redraw` when occluded; requests an immediate unpaced Frame 0 when un-occluded
    /// with non-zero size.
    pub fn set_occluded(&mut self, output_id: OutputId, occluded: bool) {
        self.sync_inner_size(output_id);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return;
        };
        let (eff, events) = state.set_occluded(occluded);
        for ev in events.into_iter().flatten() {
            log_acquire_event(output_id, ev);
        }
        self.apply_sync_effect(output_id, eff);
    }

    /// Clear `output_id`'s pending redraw flag (and sync `DisplayLink` pause if non-renderable).
    pub fn clear_redraw(&mut self, output_id: OutputId) {
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.clear_redraw();
        }
        self.sync_output_display_link(output_id);
    }

    /// Record that `output_id` successfully presented a frame at `now`, running
    /// [`crate::output_sync::OutputSyncState::on_presented`] (Wayland animation re-arm,
    /// DisplayLink `last_present_t` / unpause, or TimerPaced animation slot defer).
    pub fn note_output_presented_at(
        &mut self,
        output_id: OutputId,
        now: Instant,
        output_animating: bool,
    ) {
        let media_now = self.media_time_for(now);
        let eff = if let Some(state) = self.draw_states.get_mut(&output_id) {
            let (eff, events) = state.note_presented_at(now, media_now, output_animating);
            for ev in events.into_iter().flatten() {
                log_acquire_event(output_id, ev);
            }
            eff
        } else {
            return;
        };
        self.apply_sync_effect(output_id, eff);
    }

    /// Whether `output_id` currently has a pending redraw request.
    #[must_use]
    pub fn needs_redraw(&self, output_id: OutputId) -> bool {
        self.draw_states
            .get(&output_id)
            .is_some_and(|s| s.needs_redraw)
    }

    /// Whether `output_id` is currently occluded (`WindowEvent::Occluded(true)`).
    #[cfg(test)]
    #[must_use]
    pub fn is_occluded(&self, output_id: OutputId) -> bool {
        self.draw_states.get(&output_id).is_some_and(|s| s.occluded)
    }

    /// Cause of `output_id`'s current acquire hold, if held after a non-transient acquire failure.
    #[must_use]
    pub fn acquire_hold_cause(&self, output_id: OutputId) -> Option<AcquireHoldCause> {
        self.draw_states
            .get(&output_id)
            .and_then(|s| s.acquire_hold)
    }

    /// Whether `output_id` is currently held after an acquire give-up (`acquire_hold.is_some()`).
    #[cfg(test)]
    #[must_use]
    pub fn is_acquire_held(&self, output_id: OutputId) -> bool {
        self.acquire_hold_cause(output_id).is_some()
    }

    /// Number of redraw requests issued for `output_id` since creation.
    #[cfg(test)]
    #[must_use]
    pub fn redraw_requests(&self, output_id: OutputId) -> u64 {
        self.draw_states
            .get(&output_id)
            .map_or(0, |s| s.redraw_requests)
    }

    /// Number of pre-acquire recovery reconfigures executed on `output_id`.
    #[cfg(test)]
    #[must_use]
    pub fn pre_acquire_reconfigures(&self, output_id: OutputId) -> u64 {
        self.draw_states
            .get(&output_id)
            .map_or(0, |s| s.pre_acquire_reconfigures)
    }

    /// Whether any output screen currently has a pending redraw request.
    #[must_use]
    pub fn any_needs_redraw(&self) -> bool {
        self.draw_states.values().any(|s| s.needs_redraw)
    }

    /// Register a headless test output into `draw_states` so per-output damage, occlusion, and
    /// acquire-failure logic execute identically without an OS window.
    #[cfg(test)]
    pub fn register_test_output(&mut self, output_id: OutputId, inner_size: (u32, u32)) {
        self.draw_states
            .insert(output_id, OutputDrawState::new(inner_size));
    }

    /// Configure an explicit [`OutputSyncMode`] and cached refresh interval on a headless test
    /// output so unit tests exercise `WaylandFrame`, `DisplayLink`, and `TimerPaced` identically
    /// on Linux.
    #[cfg(test)]
    pub fn set_test_output_sync_mode(
        &mut self,
        output_id: OutputId,
        mode: OutputSyncMode,
        refresh_interval: Duration,
    ) {
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.sync = OutputSyncState::new(mode, refresh_interval);
        }
    }

    /// Convenience helper mapping `pacing_enabled` onto `TimerPaced` (`true`) or `WaylandFrame`
    /// (`false`) for headless tests.
    #[cfg(test)]
    pub fn set_test_output_pacing(
        &mut self,
        output_id: OutputId,
        pacing_enabled: bool,
        refresh_interval: Duration,
    ) {
        let mode = if pacing_enabled {
            OutputSyncMode::TimerPaced
        } else {
            OutputSyncMode::WaylandFrame
        };
        self.set_test_output_sync_mode(output_id, mode, refresh_interval);
    }

    /// Pin the virtual media-time origin (`Instant -> 0.0 s`) for deterministic zero-sleep
    /// `DisplayLink` tests.
    #[cfg(test)]
    pub fn set_test_media_origin(&mut self, origin: Instant) {
        self.test_media_origin = Some(origin);
    }

    #[cfg(test)]
    #[must_use]
    pub fn sync_state(&self, output_id: OutputId) -> Option<OutputSyncState> {
        self.draw_states.get(&output_id).map(|s| s.sync)
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_redraw_deferred(&self, output_id: OutputId) -> bool {
        self.draw_states
            .get(&output_id)
            .is_some_and(|s| s.sync.redraw_deferred)
    }

    #[cfg(test)]
    #[must_use]
    pub fn next_slot(&self, output_id: OutputId) -> Option<Instant> {
        self.draw_states
            .get(&output_id)
            .and_then(|s| s.sync.next_slot)
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_reconfigure_pending(&self, output_id: OutputId) -> bool {
        self.draw_states
            .get(&output_id)
            .is_some_and(|s| s.reconfigure_pending)
    }

    /// Override a headless test output's physical `inner_size` (e.g. `(0, 0)` for minimized).
    #[cfg(test)]
    pub fn set_test_inner_size(&mut self, output_id: OutputId, inner_size: (u32, u32)) {
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.inner_size = inner_size;
            if inner_size.0 == 0 || inner_size.1 == 0 {
                if let Some(ev) = state.finish_timeout_run("zero_size") {
                    log_acquire_event(output_id, ev);
                }
                if let Some(ev) = state.reenter_hold_if_retry_armed() {
                    log_acquire_event(output_id, ev);
                } else {
                    state.clear_redraw();
                }
            } else if !state.is_acquire_held() && !state.acquire_retry_once {
                if let Some(ev) = state.finish_timeout_run("resize") {
                    log_acquire_event(output_id, ev);
                }
                state.consecutive_acquire_reconfigures = 0;
            }
        }
    }
}
