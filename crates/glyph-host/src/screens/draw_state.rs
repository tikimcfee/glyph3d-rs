//! Per-output visibility, occlusion, acquire-hold, and redraw scheduling state machine
//! ([`OutputDrawState`]) plus structured swapchain acquire observability events.

use std::time::{Duration, Instant};

use glyph_wm::OutputId;

#[cfg(test)]
use super::DEFAULT_REFRESH_INTERVAL;
use super::{OutputSyncMode, OutputSyncState, RedrawSchedule, SyncEffect};

/// Why an output entered acquire-held state (0 Hz, no redraws, no terminal grants) after
/// swapchain texture acquisition failed for a cause that does not pass by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireHoldCause {
    Lost,
    Outdated,
    Validation,
    Occluded,
}

impl AcquireHoldCause {
    /// Stable lowercase label reported in logs and `stagectl tree` (`acquire_hold_cause`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lost => "lost",
            Self::Outdated => "outdated",
            Self::Validation => "validation",
            Self::Occluded => "occluded",
        }
    }

    /// Whether a recovery retry from this hold should reconfigure the swapchain surface before
    /// calling `get_current_texture()` (R2 + R4): `Lost`, `Outdated`, and `Validation` need a
    /// surface reconfigure, while swapchain `Occluded` does not (avoiding `configure_surface`'s
    /// unbounded `PollType::wait_indefinitely()` when un-occluding a healthy surface).
    #[must_use]
    pub const fn needs_reconfigure_before_retry(self) -> bool {
        !matches!(self, Self::Occluded)
    }
}

/// Structured observability events emitted by [`OutputDrawState`] transitions and logged via
/// `tracing` at the [`super::ScreenSet`] / `StageApp` boundary (R5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireLogEvent {
    /// Output transitioned into acquire hold (`None -> Some(cause)`).
    HoldEntered { cause: AcquireHoldCause },
    /// Output transitioned out of acquire hold (`Some(cause) -> None`).
    HoldLeft {
        cause: AcquireHoldCause,
        trigger: &'static str,
    },
    /// Renderable swapchain acquire timed out at a logged count (`1, 2, 4, 8, ...`).
    Timeout { consecutive_timeouts: u32 },
    /// An active timeout run (`consecutive_acquire_timeouts > 0`) ended (`-> 0`).
    TimeoutRunEnded {
        consecutive_timeouts: u32,
        ended_by: &'static str,
    },
}

/// Whether `count` consecutive renderable swapchain acquire timeouts should emit a warning log:
/// first timeout (`1`) and doubling counts (`2, 4, 8, 16, ...`).
#[must_use]
pub const fn should_log_timeout_count(count: u32) -> bool {
    count.is_power_of_two()
}

/// Emit one acquire observability event through `tracing` for `output_id` (R5).
pub fn log_acquire_event(output_id: OutputId, event: AcquireLogEvent) {
    match event {
        AcquireLogEvent::HoldEntered { cause } => {
            tracing::warn!(
                output = output_id.0,
                cause = cause.as_str(),
                "stage output entered acquire hold"
            );
        }
        AcquireLogEvent::HoldLeft { cause, trigger } => {
            tracing::info!(
                output = output_id.0,
                cause = cause.as_str(),
                trigger,
                "stage output left acquire hold"
            );
        }
        AcquireLogEvent::Timeout {
            consecutive_timeouts,
        } => {
            tracing::warn!(
                output = output_id.0,
                consecutive_timeouts,
                "stage surface acquire timed out; retrying next frame"
            );
        }
        AcquireLogEvent::TimeoutRunEnded {
            consecutive_timeouts,
            ended_by,
        } => {
            tracing::info!(
                output = output_id.0,
                consecutive_timeouts,
                ended_by,
                "stage surface acquire timeout run ended"
            );
        }
    }
}

/// Fixed-capacity accumulator for up to two [`AcquireLogEvent`] transitions emitted by a single
/// [`OutputDrawState`] state change.
#[derive(Default)]
struct AcquireEventPair {
    events: [Option<AcquireLogEvent>; 2],
    len: usize,
}

impl AcquireEventPair {
    fn push(&mut self, event: Option<AcquireLogEvent>) {
        if let Some(ev) = event {
            if self.len < self.events.len() {
                self.events[self.len] = Some(ev);
                self.len += 1;
            }
        }
    }

    fn into_array(self) -> [Option<AcquireLogEvent>; 2] {
        self.events
    }
}

/// Per-output visibility, occlusion, acquire-hold, and redraw scheduling state.
///
/// Single source of truth for `needs_redraw`, `occluded`, `acquire_hold`, and [`OutputSyncState`]
/// across every open output, driven by the exact same methods in live windowed runs and headless
/// unit tests.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputDrawState {
    pub needs_redraw: bool,
    pub occluded: bool,
    pub inner_size: (u32, u32),
    pub redraw_requests: u64,
    /// Consecutive `CurrentSurfaceTexture::Timeout` results since the last successful present
    /// or ending transition. Uses `u32` so long stalls never saturate at 255. `Timeout` never
    /// enters `acquire_hold` (G1); wgpu's 1 s acquire wait paces retries at ~0 CPU while
    /// terminals stay parked.
    pub consecutive_acquire_timeouts: u32,
    /// Consecutive `CurrentSurfaceTexture::{Lost, Outdated}` reconfigure retries since the last
    /// successful present (or non-held resize / un-occlude). Bounds lost/outdated retries so an
    /// unrecoverable surface cannot spin at 100% CPU.
    pub consecutive_acquire_reconfigures: u8,
    /// Cause of the current acquire hold (`Some(cause)` once swapchain acquire gives up on a
    /// non-transient cause: `Lost`/`Outdated` past the reconfigure bound, `Validation`, or
    /// `CurrentSurfaceTexture::Occluded`). While held, [`Self::is_renderable`] returns `false`
    /// so commits and damage do not ask this output to redraw and its terminals are suspended via
    /// `Op::Suspend`, holding at 0 Hz until a recovery event arms a single retry.
    pub acquire_hold: Option<AcquireHoldCause>,
    /// True while a single recovery retry from [`Self::acquire_hold`] is armed or in flight.
    /// Ensures that if that retry still fails on a non-transient outcome (`Lost`, `Outdated`,
    /// `Validation`, `Occluded`), `handle_acquire_failure` immediately returns to `acquire_hold`
    /// without scheduling another retry. Transient `Timeout` keeps `acquire_retry_once` armed
    /// and retries until the GPU responds (G1).
    pub acquire_retry_once: bool,
    /// Hold cause that armed the active `acquire_retry_once` (if any), so a mid-retry occlusion
    /// or `0x0` transition preserves the original cause and its `reconfigure_before_retry` need.
    acquire_retry_cause: Option<AcquireHoldCause>,
    /// True when the next `render_output` must reconfigure the swapchain surface *before*
    /// calling `get_current_texture()` (allowing a `Lost`/`Outdated`/`Validation` surface to
    /// recover on the first recovery retry, while skipping redundant reconfigures for `Occluded`
    /// or after `ScreenSet::resize` already reconfigured the surface).
    pub reconfigure_before_retry: bool,
    /// True when a deferred swapchain configuration change (such as `desired_maximum_frame_latency`
    /// updated while this output was `0x0`, occluded, or in `acquire_hold`) must be applied right
    /// before `get_current_texture()` once the output becomes renderable again. Preserved across
    /// `AcquireHoldCause::Occluded` recovery retries, cleared on `ScreenSet::resize` (which
    /// already reconfigures), and consumed in `begin_output_render`.
    pub reconfigure_pending: bool,
    /// Number of pre-acquire recovery reconfigures executed on this output.
    pub pre_acquire_reconfigures: u64,
    /// Unified per-output display synchronization state (`WaylandFrame`, `DisplayLink`, or
    /// `TimerPaced`).
    pub sync: OutputSyncState,
}

impl OutputDrawState {
    #[cfg(test)]
    #[must_use]
    pub const fn new(inner_size: (u32, u32)) -> Self {
        Self::new_with_sync(
            inner_size,
            DEFAULT_REFRESH_INTERVAL,
            OutputSyncMode::TimerPaced,
        )
    }

    #[must_use]
    pub const fn new_with_sync(
        inner_size: (u32, u32),
        refresh_interval: Duration,
        mode: OutputSyncMode,
    ) -> Self {
        Self {
            needs_redraw: inner_size.0 > 0 && inner_size.1 > 0,
            occluded: false,
            inner_size,
            redraw_requests: 0,
            consecutive_acquire_timeouts: 0,
            consecutive_acquire_reconfigures: 0,
            acquire_hold: None,
            acquire_retry_once: false,
            acquire_retry_cause: None,
            reconfigure_before_retry: false,
            reconfigure_pending: false,
            pre_acquire_reconfigures: 0,
            sync: OutputSyncState::new(mode, refresh_interval),
        }
    }

    /// Whether this output is currently held after a non-transient acquire failure.
    #[must_use]
    pub const fn is_acquire_held(&self) -> bool {
        self.acquire_hold.is_some()
    }

    /// Whether this output is visible, non-zero, and not held after an acquire give-up, so
    /// damage may schedule redraws and terminals hosted here remain unsuspended.
    #[must_use]
    pub const fn is_renderable(&self) -> bool {
        !self.occluded
            && self.acquire_hold.is_none()
            && self.inner_size.0 > 0
            && self.inner_size.1 > 0
    }

    /// End an active timeout run (`consecutive_acquire_timeouts > 0 -> 0`), returning a
    /// [`AcquireLogEvent::TimeoutRunEnded`] event when at least one timeout had been recorded.
    pub fn finish_timeout_run(&mut self, ended_by: &'static str) -> Option<AcquireLogEvent> {
        let prev = std::mem::take(&mut self.consecutive_acquire_timeouts);
        (prev > 0).then_some(AcquireLogEvent::TimeoutRunEnded {
            consecutive_timeouts: prev,
            ended_by,
        })
    }

    /// Enter acquire-held state for `cause`: clears `needs_redraw` and any pending single-shot
    /// retry, pauses any active `DisplayLink`, suppresses future redraws (`is_renderable()`
    /// becomes `false`, causing `sync_terminal_visibility()` to suspend hosted terminals via
    /// `Op::Suspend`), and arms `reconfigure_before_retry` according to
    /// [`AcquireHoldCause::needs_reconfigure_before_retry`]. Returns
    /// [`AcquireLogEvent::HoldEntered`] on `None -> Some(cause)`.
    pub fn enter_acquire_hold(&mut self, cause: AcquireHoldCause) -> Option<AcquireLogEvent> {
        let was_held = self.acquire_hold;
        self.acquire_hold = Some(cause);
        self.acquire_retry_once = false;
        self.acquire_retry_cause = None;
        self.reconfigure_before_retry = cause.needs_reconfigure_before_retry();
        self.needs_redraw = false;
        let _ = self.sync.pause_and_reset();
        was_held
            .is_none()
            .then_some(AcquireLogEvent::HoldEntered { cause })
    }

    /// If a single-shot recovery retry is armed (`acquire_retry_once`), abort it and re-enter
    /// `acquire_hold` preserving the original hold cause (e.g. when the window becomes occluded
    /// or `0x0` before the retry can present).
    pub fn reenter_hold_if_retry_armed(&mut self) -> Option<AcquireLogEvent> {
        if !self.acquire_retry_once {
            return None;
        }
        let cause = self
            .acquire_retry_cause
            .unwrap_or(AcquireHoldCause::Outdated);
        self.enter_acquire_hold(cause)
    }

    /// If this output is held after an acquire give-up and is otherwise visible & non-zero,
    /// release hold for a single recovery retry and schedule an immediate unpaced Frame 0 redraw.
    /// Does NOT reset bounded retry counters (only [`Self::note_presented_at`] resets them after
    /// a frame actually presents).
    ///
    /// When `already_reconfigured` is `true` (e.g. `ScreenSet::resize` just reconfigured the
    /// swapchain at the new size), `reconfigure_before_retry` is left `false` to avoid a
    /// redundant second `configure_surface()` (R4). For `AcquireHoldCause::Occluded`,
    /// `reconfigure_before_retry` is always `false`.
    pub fn request_acquire_recovery_retry(
        &mut self,
        trigger: &'static str,
        already_reconfigured: bool,
    ) -> (bool, Option<AcquireLogEvent>) {
        let Some(cause) = self.acquire_hold else {
            return (false, None);
        };
        if self.occluded || self.inner_size.0 == 0 || self.inner_size.1 == 0 {
            return (false, None);
        }
        self.acquire_hold = None;
        self.acquire_retry_once = true;
        self.acquire_retry_cause = Some(cause);
        self.reconfigure_before_retry =
            !already_reconfigured && cause.needs_reconfigure_before_retry();
        if already_reconfigured {
            self.reconfigure_pending = false;
        }
        self.sync.clear_phase_anchors();
        let redraw = self.mark_redraw_unpaced();
        (redraw, Some(AcquireLogEvent::HoldLeft { cause, trigger }))
    }

    /// Release `acquire_hold` for a single recovery retry triggered directly by an OS-requested
    /// `RedrawRequested` arriving at `begin_output_render`.
    pub fn arm_os_redraw_recovery_retry(&mut self) -> Option<AcquireLogEvent> {
        let cause = self.acquire_hold.take()?;
        self.acquire_retry_once = true;
        self.acquire_retry_cause = Some(cause);
        self.reconfigure_before_retry = cause.needs_reconfigure_before_retry();
        self.sync.clear_phase_anchors();
        self.sync.redraw_deferred = false;
        Some(AcquireLogEvent::HoldLeft {
            cause,
            trigger: "os_redraw",
        })
    }

    /// Advance or anchor `TimerPaced`'s drift-free slot right after `get_current_texture()`
    /// succeeds at `acquire_end` after blocking for `acquire_duration`.
    pub fn note_acquire_completed_at(&mut self, acquire_end: Instant, acquire_duration: Duration) {
        self.sync
            .on_acquire_completed(acquire_end, acquire_duration);
    }

    /// Apply a live swapchain configuration update (such as `desired_maximum_frame_latency`):
    /// syncs `inner_size` from `live_size` and clears phase anchors unconditionally.
    ///
    /// Returns `true` when the caller may call `surface.configure` immediately (GPU present,
    /// output renderable, and both `live_size` and `config_size` non-zero), clearing
    /// `reconfigure_pending`; otherwise latches `reconfigure_pending = true` so
    /// `ScreenSet::resize` or `begin_output_render` applies the update once renderable again.
    pub fn apply_surface_config_update(
        &mut self,
        live_size: (u32, u32),
        config_size: (u32, u32),
        has_gpu: bool,
    ) -> bool {
        self.inner_size = live_size;
        self.sync.clear_phase_anchors();
        let can_configure = has_gpu
            && self.is_renderable()
            && live_size.0 > 0
            && live_size.1 > 0
            && config_size.0 > 0
            && config_size.1 > 0;
        if can_configure {
            self.reconfigure_pending = false;
            true
        } else {
            self.reconfigure_pending = true;
            false
        }
    }

    /// Schedule an event-driven redraw at `now` / `media_now`.
    pub fn mark_redraw_at(&mut self, now: Instant, media_now: f64) -> (RedrawSchedule, SyncEffect) {
        if !self.is_renderable() {
            self.needs_redraw = false;
            let eff = self.sync.pause_and_reset();
            return (RedrawSchedule::Skip, eff);
        }
        let already_in_flight = self.needs_redraw && !self.sync.redraw_deferred;
        let (schedule, eff) = self.sync.on_mark_redraw(now, media_now, already_in_flight);
        self.needs_redraw = true;
        if eff.request_redraw {
            self.redraw_requests = self.redraw_requests.wrapping_add(1);
        }
        (schedule, eff)
    }

    /// Schedule an animation redraw unified with [`OutputSyncState`] at `now` / `media_now`.
    pub fn mark_animating_at(&mut self, now: Instant, media_now: f64) -> SyncEffect {
        if !self.is_renderable() {
            self.needs_redraw = false;
            return self.sync.pause_and_reset();
        }
        let already_in_flight = self.needs_redraw && !self.sync.redraw_deferred;
        let (eff, needs) = self
            .sync
            .on_mark_animating(now, media_now, already_in_flight);
        if needs {
            self.needs_redraw = true;
        }
        if eff.request_redraw {
            self.redraw_requests = self.redraw_requests.wrapping_add(1);
        }
        eff
    }

    /// Handle a hardware VSync tick (`HostUserEvent::Vsync`) on a `DisplayLink` output.
    pub fn on_vsync(
        &mut self,
        timestamp: f64,
        duration: f64,
        output_animating: bool,
    ) -> SyncEffect {
        let renderable = self.is_renderable();
        let (eff, next_needs) = self.sync.on_vsync(
            timestamp,
            duration,
            renderable,
            output_animating,
            self.needs_redraw,
        );
        self.needs_redraw = next_needs;
        if eff.request_redraw {
            self.redraw_requests = self.redraw_requests.wrapping_add(1);
        }
        eff
    }

    /// Release a deferred `TimerPaced` redraw once `now` reaches `next_slot`, re-checking
    /// renderability (occluded, `0x0`, acquire-held). Returns `true` when the caller must call
    /// `window.request_redraw()`.
    pub fn release_due_redraw_at(&mut self, now: Instant) -> bool {
        if !self.is_renderable() {
            self.needs_redraw = false;
            let _ = self.sync.pause_and_reset();
            return false;
        }
        if self.sync.release_due_timer(now, self.needs_redraw) {
            self.redraw_requests = self.redraw_requests.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Earliest remaining `TimerPaced` deadline on this output (`None` for `WaylandFrame` and
    /// `DisplayLink`).
    #[must_use]
    pub fn deferred_redraw_deadline(&self) -> Option<Instant> {
        self.sync
            .timer_deadline(self.is_renderable(), self.needs_redraw)
    }

    /// Drain the count of event-driven redraws deferred on this output since the last drain.
    pub fn take_gated_redraws(&mut self) -> u64 {
        self.sync.take_gated_redraws()
    }

    /// Unpaced immediate redraw bypassing pacing (used by un-occlusion, resize/reconfigure, and
    /// acquire-failure recovery retries so recovery never waits on a paused link or future slot).
    /// Occluded, zero-sized, or acquire-held outputs are still never scheduled.
    pub fn mark_redraw_unpaced(&mut self) -> bool {
        if !self.is_renderable() {
            self.needs_redraw = false;
            let _ = self.sync.pause_and_reset();
            return false;
        }
        let _ = self.sync.on_mark_unpaced();
        self.needs_redraw = true;
        self.redraw_requests = self.redraw_requests.wrapping_add(1);
        true
    }

    /// Alias for [`Self::mark_redraw_unpaced`] (used directly by recovery and resize paths).
    pub fn mark_redraw(&mut self) -> bool {
        self.mark_redraw_unpaced()
    }

    /// Apply a physical resize or scale-factor change (`WindowEvent::Resized` /
    /// `WindowEvent::ScaleFactorChanged`). Returns `(sync_effect, log_events)`.
    ///
    /// - Zero dimensions end any active timeout run, pause any active `DisplayLink`, re-enter hold
    ///   if a recovery retry was armed, and clear `needs_redraw`.
    /// - Non-zero dimensions while held arm a single immediate unpaced recovery retry (when not
    ///   occluded) without resetting bounded retry counters; `already_reconfigured` avoids
    ///   double-reconfiguring after `ScreenSet::resize` (R4).
    /// - Non-zero dimensions while healthy end any timeout run, reset reconfigure retries, and
    ///   draw an immediate unpaced Frame 0.
    pub fn on_resized(
        &mut self,
        inner_size: (u32, u32),
        scale_changed: bool,
        already_reconfigured: bool,
    ) -> (SyncEffect, [Option<AcquireLogEvent>; 2]) {
        let mut events = AcquireEventPair::default();
        let trigger = if scale_changed {
            "scale_factor"
        } else {
            "resize"
        };
        self.inner_size = inner_size;
        if inner_size.0 == 0 || inner_size.1 == 0 {
            let pause_eff = self.sync.pause_and_reset();
            events.push(self.finish_timeout_run("zero_size"));
            if let Some(ev) = self.reenter_hold_if_retry_armed() {
                events.push(Some(ev));
            } else {
                self.needs_redraw = false;
            }
            return (pause_eff, events.into_array());
        }
        self.sync.clear_phase_anchors();
        if already_reconfigured {
            self.reconfigure_pending = false;
        }
        if self.acquire_hold.is_some() {
            let (redraw, ev) = self.request_acquire_recovery_retry(trigger, already_reconfigured);
            events.push(ev);
            return (
                SyncEffect {
                    request_redraw: redraw,
                    ..SyncEffect::default()
                },
                events.into_array(),
            );
        }
        if already_reconfigured {
            self.reconfigure_before_retry = false;
        }
        if !self.occluded && !self.acquire_retry_once {
            events.push(self.finish_timeout_run(trigger));
            self.consecutive_acquire_reconfigures = 0;
        }
        let redraw = self.mark_redraw_unpaced();
        (
            SyncEffect {
                request_redraw: redraw,
                ..SyncEffect::default()
            },
            events.into_array(),
        )
    }

    /// Update occlusion state (`WindowEvent::Occluded`). Returns `(sync_effect, log_events)`.
    /// Occluding pauses any active `DisplayLink` and clears `dirty`/`last_present_t`; un-occluding
    /// draws an immediate unpaced Frame 0 (or arms a single recovery retry from `acquire_hold`).
    pub fn set_occluded(&mut self, occluded: bool) -> (SyncEffect, [Option<AcquireLogEvent>; 2]) {
        let mut events = AcquireEventPair::default();
        self.occluded = occluded;
        if occluded {
            let pause_eff = self.sync.pause_and_reset();
            events.push(self.finish_timeout_run("window_occluded"));
            if let Some(ev) = self.reenter_hold_if_retry_armed() {
                events.push(Some(ev));
            } else {
                self.needs_redraw = false;
            }
            (pause_eff, events.into_array())
        } else if self.acquire_hold.is_some() {
            self.sync.clear_phase_anchors();
            let (redraw, ev) = self.request_acquire_recovery_retry("unoccluded", false);
            events.push(ev);
            (
                SyncEffect {
                    request_redraw: redraw,
                    ..SyncEffect::default()
                },
                events.into_array(),
            )
        } else if self.acquire_retry_once {
            self.sync.clear_phase_anchors();
            let redraw = self.mark_redraw_unpaced();
            (
                SyncEffect {
                    request_redraw: redraw,
                    ..SyncEffect::default()
                },
                events.into_array(),
            )
        } else {
            self.sync.clear_phase_anchors();
            events.push(self.finish_timeout_run("unoccluded"));
            self.consecutive_acquire_reconfigures = 0;
            let redraw = self.mark_redraw_unpaced();
            (
                SyncEffect {
                    request_redraw: redraw,
                    ..SyncEffect::default()
                },
                events.into_array(),
            )
        }
    }

    /// Clear `needs_redraw` and any deferred or DisplayLink dirty redraw flags (called on early
    /// returns from `render_output`). Pauses `DisplayLink` if the output is no longer renderable.
    pub fn clear_redraw(&mut self) {
        self.needs_redraw = false;
        self.sync.redraw_deferred = false;
        self.sync.dl_dirty = false;
        if !self.is_renderable() {
            let _ = self.sync.pause_and_reset();
        }
    }

    /// Record a completed `present()` on this output: ends any active timeout run
    /// (`ended_by = "presented"`), exits any acquire hold / single-shot retry state, resets
    /// bounded acquire retry counters, and runs [`OutputSyncState::on_presented`] (which re-arms
    /// `WaylandFrame` animations, records `dl_last_present_t` / unpauses `DisplayLink`, or defers
    /// `TimerPaced` animations to `next_slot`).
    pub fn note_presented_at(
        &mut self,
        now: Instant,
        media_now: f64,
        output_animating: bool,
    ) -> (SyncEffect, [Option<AcquireLogEvent>; 2]) {
        let mut events = AcquireEventPair::default();
        events.push(self.finish_timeout_run("presented"));
        if let Some(cause) = self.acquire_hold.take() {
            events.push(Some(AcquireLogEvent::HoldLeft {
                cause,
                trigger: "presented",
            }));
        }
        self.acquire_retry_once = false;
        self.acquire_retry_cause = None;
        self.reconfigure_before_retry = false;
        self.consecutive_acquire_reconfigures = 0;
        let (eff, next_needs) = self.sync.on_presented(now, media_now, output_animating);
        self.needs_redraw = next_needs;
        if eff.request_redraw {
            self.redraw_requests = self.redraw_requests.wrapping_add(1);
        }
        (eff, events.into_array())
    }

    /// Convenience wrapper for unit tests that only inspect post-present acquire log events.
    #[cfg(test)]
    pub fn note_presented(&mut self) -> [Option<AcquireLogEvent>; 2] {
        self.note_presented_at(Instant::now(), 0.0, false).1
    }
}
