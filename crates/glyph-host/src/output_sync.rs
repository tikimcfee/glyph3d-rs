//! Cross-platform per-output display synchronization state machine (`OutputSync`).
//!
//! Unifies event-driven redraws and animations behind one per-output pacing contract:
//! - [`OutputSyncMode::WaylandFrame`]: Linux Wayland compositor `pre_present_notify()` /
//!   `wl_surface.frame` paces both events and animations at each output's native refresh rate
//!   (`ControlFlow::Wait`, zero global animation timers).
//! - [`OutputSyncMode::DisplayLink`]: macOS 14+ hardware `CADisplayLink` with leading-edge
//!   immediate Frame 0 from idle, 1.5 ms late-arrival guard preventing FIFO depth > 1, and
//!   `setPaused(true)` on the first clean idle tick (true 0 Hz, `ControlFlow::Wait`).
//! - [`OutputSyncMode::TimerPaced`]: Linux X11, macOS < 14, and headless tests — unified
//!   drift-free per-output timer slot (`prev_slot + refresh`) snapping to `acquire_end + refresh`
//!   only when `acquire_duration > 0.25 * refresh_interval`.
//!
//! All state transitions are 100% pure Rust with explicit timestamps so every macOS, Wayland, and
//! X11 edge case is tested deterministically on Linux without wall-clock sleeps.

use std::time::{Duration, Instant};

/// Fallback display refresh interval when a display reports no refresh rate (e.g. headless or
/// virtual compositors): 60 Hz (`16_667 µs`), avoiding 2 frames/refresh on unknown 60 Hz monitors.
pub const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_micros(16_667);

/// Minimum clamped refresh interval (360 Hz).
pub const MIN_REFRESH_INTERVAL_SECS: f64 = 1.0 / 360.0;
/// Maximum clamped refresh interval (30 Hz).
pub const MAX_REFRESH_INTERVAL_SECS: f64 = 1.0 / 30.0;

/// WindowServer latch margin (1.5 ms) for the macOS `DisplayLink` late-arrival guard: if Frame 0
/// presented within `1.5 ms` before `V_1` (`timestamp <= last_present_t + 0.0015`), it missed
/// `V_1` and is already queued for `V_2`, so `D_1` skips drawing while staying `Active` so `D_2`
/// draws with fresher coalesced data (keeping Metal FIFO depth <= 1).
pub const DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS: f64 = 0.0015;

/// Per-output display synchronization strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputSyncMode {
    /// Linux Wayland: compositor `pre_present_notify()` / `wl_surface.frame` paces both events
    /// and animations per output (`ControlFlow::Wait`).
    #[cfg_attr(
        all(target_os = "macos", not(test)),
        expect(
            dead_code,
            reason = "constructed on Linux Wayland and cross-platform sync tests"
        )
    )]
    WaylandFrame,
    /// macOS 14+ `CADisplayLink` bound to the output's `NSWindow` (`ControlFlow::Wait`).
    DisplayLink,
    /// Linux X11, macOS < 14, and headless tests: unified drift-free per-output timer slot
    /// folded into `ControlFlow::WaitUntil(slot)`.
    TimerPaced,
}

/// Hardware `CADisplayLink` 2-state lifecycle (`Idle` = paused 0 Hz, `Active` = running on VSync).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayLinkState {
    /// Display link is paused (`setPaused(true)` -> 0 Hz).
    Idle,
    /// Display link is running (`setPaused(false)`), delivering hardware VSync callbacks.
    Active,
}

/// Side effects requested by an [`OutputSyncState`] transition for the windowing host to execute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncEffect {
    /// Caller must call `window.request_redraw()`.
    pub request_redraw: bool,
    /// When `Some(paused)`, caller must call `display_link.set_paused(paused)`.
    pub display_link_paused: Option<bool>,
    /// For [`OutputSyncMode::TimerPaced`]: redraw was deferred until this slot deadline.
    pub wait_until: Option<Instant>,
}

/// Outcome of scheduling an event-driven redraw on an output at an explicit timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedrawSchedule {
    /// Output is renderable and ready now (Frame 0, Wayland, or due TimerPaced): caller invoked
    /// `window.request_redraw()`.
    Request,
    /// Output is renderable and `TimerPaced` with `now < slot`: `needs_redraw` stays `true` and
    /// OS `request_redraw()` is deferred until `slot`.
    Gated(Instant),
    /// Output is renderable and `DisplayLink` coalesced this mark onto the next hardware VSync
    /// tick (`Active` display link, no immediate `window.request_redraw()`).
    DeferredDisplayLink,
    /// No new OS `request_redraw()` is needed: either the output is occluded, `0x0`, or
    /// `acquire_held` (with `needs_redraw` cleared), or a redraw is already in flight and this
    /// mark coalesced into it without deferring.
    Skip,
}

/// Pure cross-platform synchronization state owned by each output's draw state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputSyncState {
    pub mode: OutputSyncMode,
    /// Cached display refresh interval for this output (clamped 30–360 Hz; defaults to 60 Hz).
    pub refresh_interval: Duration,
    /// Earliest instant at which the next `TimerPaced` frame may call `window.request_redraw()`,
    /// advanced drift-free (`prev_slot + refresh`) or snapped on VSync acquire block.
    pub next_slot: Option<Instant>,
    /// True while `needs_redraw` is latched `true` and the OS `request_redraw()` is deferred
    /// waiting for either `next_slot` (`TimerPaced`) or the next VSync (`DisplayLink`).
    pub redraw_deferred: bool,
    /// Current `CADisplayLink` paused/active state (`Idle` for non-`DisplayLink` modes).
    pub dl_state: DisplayLinkState,
    /// Pending event damage waiting for the next `DisplayLink` VSync tick.
    pub dl_dirty: bool,
    /// Whether the output is currently animating under `DisplayLink`.
    pub dl_animating: bool,
    /// CoreAnimation media timestamp (seconds) recorded when the last frame finished presenting
    /// (used for leading-edge Frame 0 spacing and the 1.5 ms late-arrival guard).
    pub dl_last_present_t: Option<f64>,
    /// Count of event-driven redraw marks gated/deferred on this output (drained into metrics).
    pub gated_redraws: u64,
}

impl OutputSyncState {
    #[must_use]
    pub const fn new(mode: OutputSyncMode, refresh_interval: Duration) -> Self {
        Self {
            mode,
            refresh_interval,
            next_slot: None,
            redraw_deferred: false,
            dl_state: DisplayLinkState::Idle,
            dl_dirty: false,
            dl_animating: false,
            dl_last_present_t: None,
            gated_redraws: 0,
        }
    }

    /// Update the cached refresh interval from an OS monitor query; clears `next_slot` on rate
    /// changes so `TimerPaced` re-anchors cleanly at the new cadence.
    pub fn set_refresh_interval(&mut self, refresh_interval: Duration) {
        if self.refresh_interval != refresh_interval {
            self.refresh_interval = refresh_interval;
            self.next_slot = None;
        }
    }

    /// Update the cached refresh interval from a `CADisplayLink::duration()` value in seconds,
    /// clamping to 30–360 Hz and ignoring non-finite or non-positive values.
    pub fn update_refresh_from_secs(&mut self, duration_secs: f64) {
        if duration_secs.is_finite() && duration_secs > 0.0 {
            let clamped = duration_secs.clamp(MIN_REFRESH_INTERVAL_SECS, MAX_REFRESH_INTERVAL_SECS);
            self.refresh_interval = Duration::from_secs_f64(clamped);
        }
    }

    /// Whether the hardware display link should currently be paused.
    #[cfg(any(target_os = "macos", test))]
    #[must_use]
    pub const fn is_display_link_paused(&self) -> bool {
        matches!(self.dl_state, DisplayLinkState::Idle)
    }

    /// Schedule an event-driven redraw on a **renderable** output.
    ///
    /// `already_in_flight` is `true` when `needs_redraw && !redraw_deferred` (an OS redraw is
    /// already queued for this run-loop turn and has not presented yet).
    pub fn on_mark_redraw(
        &mut self,
        now: Instant,
        media_now: f64,
        already_in_flight: bool,
    ) -> (RedrawSchedule, SyncEffect) {
        match self.mode {
            OutputSyncMode::WaylandFrame => {
                self.redraw_deferred = false;
                (
                    RedrawSchedule::Request,
                    SyncEffect {
                        request_redraw: true,
                        ..SyncEffect::default()
                    },
                )
            }
            OutputSyncMode::DisplayLink => {
                if already_in_flight {
                    return (RedrawSchedule::Skip, SyncEffect::default());
                }
                match self.dl_state {
                    DisplayLinkState::Idle => {
                        let refresh_secs = self.refresh_interval.as_secs_f64();
                        let ready_for_frame0 = self
                            .dl_last_present_t
                            .is_none_or(|t| (media_now - t) >= refresh_secs);
                        if ready_for_frame0 {
                            self.dl_dirty = false;
                            self.redraw_deferred = false;
                            (
                                RedrawSchedule::Request,
                                SyncEffect {
                                    request_redraw: true,
                                    ..SyncEffect::default()
                                },
                            )
                        } else {
                            self.dl_dirty = true;
                            self.dl_state = DisplayLinkState::Active;
                            self.redraw_deferred = true;
                            self.gated_redraws = self.gated_redraws.saturating_add(1);
                            (
                                RedrawSchedule::DeferredDisplayLink,
                                SyncEffect {
                                    display_link_paused: Some(false),
                                    ..SyncEffect::default()
                                },
                            )
                        }
                    }
                    DisplayLinkState::Active => {
                        self.dl_dirty = true;
                        self.redraw_deferred = true;
                        self.gated_redraws = self.gated_redraws.saturating_add(1);
                        (RedrawSchedule::DeferredDisplayLink, SyncEffect::default())
                    }
                }
            }
            OutputSyncMode::TimerPaced => {
                if let Some(slot) = self.next_slot {
                    if now < slot {
                        if already_in_flight {
                            return (RedrawSchedule::Skip, SyncEffect::default());
                        }
                        self.redraw_deferred = true;
                        self.gated_redraws = self.gated_redraws.saturating_add(1);
                        return (
                            RedrawSchedule::Gated(slot),
                            SyncEffect {
                                wait_until: Some(slot),
                                ..SyncEffect::default()
                            },
                        );
                    }
                }
                self.redraw_deferred = false;
                (
                    RedrawSchedule::Request,
                    SyncEffect {
                        request_redraw: true,
                        ..SyncEffect::default()
                    },
                )
            }
        }
    }

    /// Schedule an animation frame on a **renderable** output, unified with event pacing so
    /// animations never inject mid-refresh overpaced frames.
    ///
    /// Returns `(effect, set_needs_redraw)`.
    pub fn on_mark_animating(
        &mut self,
        now: Instant,
        media_now: f64,
        already_in_flight: bool,
    ) -> (SyncEffect, bool) {
        match self.mode {
            OutputSyncMode::WaylandFrame => {
                if already_in_flight {
                    return (SyncEffect::default(), true);
                }
                self.redraw_deferred = false;
                (
                    SyncEffect {
                        request_redraw: true,
                        ..SyncEffect::default()
                    },
                    true,
                )
            }
            OutputSyncMode::DisplayLink => {
                self.dl_animating = true;
                if already_in_flight {
                    return (SyncEffect::default(), true);
                }
                match self.dl_state {
                    DisplayLinkState::Idle => {
                        let refresh_secs = self.refresh_interval.as_secs_f64();
                        let ready_for_frame0 = self
                            .dl_last_present_t
                            .is_none_or(|t| (media_now - t) >= refresh_secs);
                        if ready_for_frame0 {
                            self.dl_dirty = false;
                            self.redraw_deferred = false;
                            (
                                SyncEffect {
                                    request_redraw: true,
                                    ..SyncEffect::default()
                                },
                                true,
                            )
                        } else {
                            self.dl_dirty = true;
                            self.dl_state = DisplayLinkState::Active;
                            self.redraw_deferred = true;
                            (
                                SyncEffect {
                                    display_link_paused: Some(false),
                                    ..SyncEffect::default()
                                },
                                true,
                            )
                        }
                    }
                    DisplayLinkState::Active => {
                        // Display link is already running; `dl_animating = true` keeps it ticking
                        // on VSync without issuing a mid-interval redraw.
                        (SyncEffect::default(), self.dl_dirty)
                    }
                }
            }
            OutputSyncMode::TimerPaced => {
                if already_in_flight {
                    return (SyncEffect::default(), true);
                }
                if let Some(slot) = self.next_slot {
                    if now < slot {
                        self.redraw_deferred = true;
                        return (
                            SyncEffect {
                                wait_until: Some(slot),
                                ..SyncEffect::default()
                            },
                            true,
                        );
                    }
                }
                self.redraw_deferred = false;
                (
                    SyncEffect {
                        request_redraw: true,
                        ..SyncEffect::default()
                    },
                    true,
                )
            }
        }
    }

    /// Unpaced immediate redraw for recovery transitions (un-occlude, resize, acquire retry)
    /// so recovery never waits for a paused display link or deferred timer slot.
    pub fn on_mark_unpaced(&mut self) -> SyncEffect {
        self.redraw_deferred = false;
        self.dl_dirty = false;
        SyncEffect {
            request_redraw: true,
            ..SyncEffect::default()
        }
    }

    /// Advance or anchor `TimerPaced`'s drift-free slot right after `get_current_texture()`
    /// succeeds at `acquire_end` after blocking for `acquire_duration`.
    ///
    /// - Normally advances drift-free from `prev_slot + refresh_interval` (zero `-1 ms` drift).
    /// - Snaps to `acquire_end + refresh_interval` ONLY when `acquire_duration > 0.25 * refresh`
    ///   (real VSync phase lock) or when starting fresh from idle / after a >1-frame stall.
    /// - No-op (keeps `next_slot = None`) for `WaylandFrame` and `DisplayLink`.
    pub fn on_acquire_completed(&mut self, acquire_end: Instant, acquire_duration: Duration) {
        if self.mode != OutputSyncMode::TimerPaced {
            self.next_slot = None;
            return;
        }
        let snap_threshold = self.refresh_interval / 4;
        let snapped = acquire_duration > snap_threshold;
        let next = match self.next_slot {
            Some(prev) if !snapped && prev <= acquire_end => {
                let candidate = prev + self.refresh_interval;
                if candidate > acquire_end {
                    candidate
                } else {
                    acquire_end + self.refresh_interval
                }
            }
            _ => acquire_end + self.refresh_interval,
        };
        self.next_slot = Some(next);
    }

    /// Post-present hook after `gpu.queue.present()` completes for this output.
    ///
    /// Returns `(effect, next_needs_redraw)`:
    /// - `WaylandFrame`: if `output_animating`, immediately re-arms `window.request_redraw()` so
    ///   the next animation frame rides `wl_surface.frame` (`ControlFlow::Wait`).
    /// - `DisplayLink`: records `dl_last_present_t = Some(media_now)`; if `output_animating` and
    ///   `Idle`, transitions to `Active` and unpauses the display link for Frame 1+.
    /// - `TimerPaced`: if `output_animating`, defers the next frame until `next_slot` (anchored
    ///   by [`Self::on_acquire_completed`]).
    pub fn on_presented(
        &mut self,
        now: Instant,
        media_now: f64,
        output_animating: bool,
    ) -> (SyncEffect, bool) {
        match self.mode {
            OutputSyncMode::WaylandFrame => {
                self.redraw_deferred = false;
                if output_animating {
                    (
                        SyncEffect {
                            request_redraw: true,
                            ..SyncEffect::default()
                        },
                        true,
                    )
                } else {
                    (SyncEffect::default(), false)
                }
            }
            OutputSyncMode::DisplayLink => {
                self.dl_last_present_t = Some(media_now);
                self.dl_animating = output_animating;
                self.dl_dirty = false;
                self.redraw_deferred = false;
                if output_animating && self.dl_state == DisplayLinkState::Idle {
                    self.dl_state = DisplayLinkState::Active;
                    (
                        SyncEffect {
                            display_link_paused: Some(false),
                            ..SyncEffect::default()
                        },
                        false,
                    )
                } else {
                    (SyncEffect::default(), false)
                }
            }
            OutputSyncMode::TimerPaced => {
                if output_animating {
                    let slot = *self.next_slot.get_or_insert(now + self.refresh_interval);
                    if now < slot {
                        self.redraw_deferred = true;
                        (
                            SyncEffect {
                                wait_until: Some(slot),
                                ..SyncEffect::default()
                            },
                            true,
                        )
                    } else {
                        self.redraw_deferred = false;
                        (
                            SyncEffect {
                                request_redraw: true,
                                ..SyncEffect::default()
                            },
                            true,
                        )
                    }
                } else {
                    self.redraw_deferred = false;
                    (SyncEffect::default(), false)
                }
            }
        }
    }

    /// Handle a hardware VSync tick (`HostUserEvent::Vsync`) for a `DisplayLink` output.
    ///
    /// Returns `(effect, next_needs_redraw)`:
    /// - Updates cached `refresh_interval = duration`.
    /// - Non-renderable or stale-while-`Idle` ticks never request a redraw (and pause if active).
    /// - In-flight redraw (`current_needs_redraw && !redraw_deferred`): stays `Active`, emits no
    ///   effect, and preserves `needs_redraw = true` so FIFO depth stays `<= 1` and
    ///   `already_in_flight` is never clobbered before `on_presented()`.
    /// - First clean tick (`!dirty && !animating`): transitions `Active -> Idle`, clears
    ///   `dl_last_present_t = None`, and returns `display_link_paused: Some(true)` (true 0 Hz).
    /// - Late-arrival guard (`timestamp <= last_present_t + 1.5 ms`): skips drawing on `D_1`
    ///   while staying `Active` so `D_2` draws with fresher coalesced data (FIFO depth <= 1).
    /// - Otherwise consumes `dl_dirty` and returns `request_redraw: true`.
    pub fn on_vsync(
        &mut self,
        timestamp: f64,
        duration: f64,
        renderable: bool,
        output_animating: bool,
        current_needs_redraw: bool,
    ) -> (SyncEffect, bool) {
        self.update_refresh_from_secs(duration);
        if self.mode != OutputSyncMode::DisplayLink {
            return (SyncEffect::default(), current_needs_redraw);
        }
        if !renderable {
            return (self.pause_and_reset(), false);
        }
        if self.dl_state == DisplayLinkState::Idle {
            // Stale VSync event queued before pause: ignore without clobbering `dl_last_present_t`
            // or an in-flight leading-edge Frame 0.
            return (SyncEffect::default(), current_needs_redraw);
        }
        self.dl_animating = output_animating;
        if current_needs_redraw && !self.redraw_deferred {
            // A VSync-triggered or unpaced recovery redraw is already in flight and has not
            // presented yet: stay Active without issuing a duplicate redraw (keeps FIFO depth <= 1)
            // and without clobbering `needs_redraw` / `dl_last_present_t`.
            return (SyncEffect::default(), true);
        }
        if !self.dl_dirty && !output_animating {
            self.dl_state = DisplayLinkState::Idle;
            self.dl_dirty = false;
            self.dl_animating = false;
            self.dl_last_present_t = None;
            self.redraw_deferred = false;
            return (
                SyncEffect {
                    display_link_paused: Some(true),
                    ..SyncEffect::default()
                },
                false,
            );
        }
        if self
            .dl_last_present_t
            .is_some_and(|last_t| timestamp <= last_t + DISPLAY_LINK_LATE_ARRIVAL_GUARD_SECS)
        {
            // Frame 0 (or a slow previous frame) landed within 1.5 ms of this VSync and is queued
            // for the next scanout: skip drawing on this tick while staying Active.
            return (SyncEffect::default(), self.dl_dirty);
        }
        self.dl_dirty = false;
        self.redraw_deferred = false;
        (
            SyncEffect {
                request_redraw: true,
                ..SyncEffect::default()
            },
            true,
        )
    }

    /// Pause any active `DisplayLink` and clear all pending pacing state (called on occlusion,
    /// `0x0` resize, or entering `acquire_hold`).
    pub fn pause_and_reset(&mut self) -> SyncEffect {
        self.next_slot = None;
        self.redraw_deferred = false;
        self.dl_dirty = false;
        self.dl_animating = false;
        self.dl_last_present_t = None;
        let was_active =
            self.mode == OutputSyncMode::DisplayLink && self.dl_state == DisplayLinkState::Active;
        self.dl_state = DisplayLinkState::Idle;
        if was_active {
            SyncEffect {
                display_link_paused: Some(true),
                ..SyncEffect::default()
            }
        } else {
            SyncEffect::default()
        }
    }

    /// Clear phase anchors on recovery / resize / surface config updates so the next frame draws
    /// immediately without waiting on stale pacing phase.
    pub fn clear_phase_anchors(&mut self) {
        self.next_slot = None;
        self.dl_last_present_t = None;
    }

    /// Release a deferred `TimerPaced` redraw once `now` reaches `next_slot`.
    pub fn release_due_timer(&mut self, now: Instant, needs_redraw: bool) -> bool {
        if self.mode != OutputSyncMode::TimerPaced || !needs_redraw || !self.redraw_deferred {
            return false;
        }
        if self.next_slot.is_some_and(|slot| now < slot) {
            return false;
        }
        self.redraw_deferred = false;
        true
    }

    /// Remaining `TimerPaced` wakeup deadline for `ControlFlow::WaitUntil`, if any.
    /// Always `None` for `WaylandFrame` and `DisplayLink` (they stay on `ControlFlow::Wait`).
    #[must_use]
    pub fn timer_deadline(&self, renderable: bool, needs_redraw: bool) -> Option<Instant> {
        if self.mode == OutputSyncMode::TimerPaced
            && renderable
            && needs_redraw
            && self.redraw_deferred
        {
            self.next_slot
        } else {
            None
        }
    }

    /// Drain the count of event-driven redraws gated/deferred since the last drain.
    pub fn take_gated_redraws(&mut self) -> u64 {
        std::mem::take(&mut self.gated_redraws)
    }
}

#[cfg(test)]
mod verify_pacing;

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL_60: Duration = Duration::from_micros(16_667);

    #[test]
    fn display_link_idle_draws_frame0_immediately_and_slow_typing_stays_idle() {
        let t0 = Instant::now();
        let mut sync = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);
        assert_eq!(sync.dl_state, DisplayLinkState::Idle);
        assert!(sync.is_display_link_paused());

        // Idle keystroke 1 at t = 10.000 s -> immediate Frame 0 (0 ms wait), stays Idle!
        let (sched, eff) = sync.on_mark_redraw(t0, 10.000, false);
        assert_eq!(sched, RedrawSchedule::Request);
        assert!(eff.request_redraw);
        assert_eq!(eff.display_link_paused, None);
        assert_eq!(sync.dl_state, DisplayLinkState::Idle);
        assert_eq!(sync.gated_redraws, 0);

        // Coalescing a second event before Frame 0 presents stays Idle and skips extra redraw.
        let (sched_coal, eff_coal) = sync.on_mark_redraw(t0, 10.0005, true);
        assert_eq!(sched_coal, RedrawSchedule::Skip);
        assert_eq!(eff_coal, SyncEffect::default());
        assert_eq!(sync.dl_state, DisplayLinkState::Idle);

        // Present Frame 0 at t = 10.002 s -> records last_present_t, stays Idle (0 DisplayLink ticks).
        let (post_eff, post_redraw) = sync.on_presented(t0, 10.002, false);
        assert_eq!(post_eff, SyncEffect::default());
        assert!(!post_redraw);
        assert_eq!(sync.dl_state, DisplayLinkState::Idle);
        assert_eq!(sync.dl_last_present_t, Some(10.002));

        // Slow typing 100 ms later (>= 16.667 ms) -> immediate Frame 0 again, still 0 DisplayLink ticks!
        let (sched2, eff2) = sync.on_mark_redraw(t0 + Duration::from_millis(100), 10.102, false);
        assert_eq!(sched2, RedrawSchedule::Request);
        assert!(eff2.request_redraw);
        assert_eq!(eff2.display_link_paused, None);
        assert_eq!(sync.dl_state, DisplayLinkState::Idle);
        assert_eq!(sync.timer_deadline(true, true), None);
    }

    #[test]
    fn display_link_burst_unpauses_coalesces_and_pauses_on_first_clean_vsync() {
        let t0 = Instant::now();
        let mut sync = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);

        // Frame 0 immediate at t = 1.000 s, presented at t = 1.002 s.
        let (sched0, eff0) = sync.on_mark_redraw(t0, 1.000, false);
        assert_eq!(sched0, RedrawSchedule::Request);
        assert!(eff0.request_redraw);
        let _ = sync.on_presented(t0, 1.002, false);

        // Burst commit #2 arrives 5 ms later (< 16.667 ms) -> unpauses DisplayLink, defers redraw!
        let (sched1, eff1) = sync.on_mark_redraw(t0, 1.007, false);
        assert_eq!(sched1, RedrawSchedule::DeferredDisplayLink);
        assert!(!eff1.request_redraw);
        assert_eq!(eff1.display_link_paused, Some(false));
        assert_eq!(sync.dl_state, DisplayLinkState::Active);
        assert!(sync.dl_dirty);
        assert_eq!(sync.gated_redraws, 1);

        // Burst commit #3 arrives 8 ms later while Active -> coalesces without unpausing again.
        let (sched2, eff2) = sync.on_mark_redraw(t0, 1.010, false);
        assert_eq!(sched2, RedrawSchedule::DeferredDisplayLink);
        assert_eq!(eff2, SyncEffect::default());
        assert!(sync.dl_dirty);
        assert_eq!(sync.gated_redraws, 2);

        // Hardware VSync D_1 at 1.01667 s (> 1.002 + 0.0015) -> consumes dirty, requests redraw!
        let (vsync1, needs1) = sync.on_vsync(1.01667, 1.0 / 60.0, true, false, true);
        assert!(vsync1.request_redraw);
        assert_eq!(vsync1.display_link_paused, None);
        assert!(needs1);
        assert!(!sync.dl_dirty);
        assert_eq!(sync.dl_state, DisplayLinkState::Active);

        // Frame 1 presents at 1.0185 s.
        let _ = sync.on_presented(t0, 1.0185, false);

        // Next hardware VSync D_2 at 1.03333 s with !dirty && !animating -> pauses DisplayLink (0 Hz)
        // and clears last_present_t!
        let (vsync2, needs2) = sync.on_vsync(1.03333, 1.0 / 60.0, true, false, false);
        assert!(!vsync2.request_redraw);
        assert_eq!(vsync2.display_link_paused, Some(true));
        assert!(!needs2);
        assert_eq!(sync.dl_state, DisplayLinkState::Idle);
        assert_eq!(sync.dl_last_present_t, None);
    }

    #[test]
    fn display_link_late_arrival_guard_skips_d1_and_draws_on_d2() {
        let t0 = Instant::now();
        let mut sync = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);

        // Frame 0 arrives late at t = 0.0158 s (0.867 ms before V_1 = 0.016667 s) -> queued for V_2.
        let (sched0, eff0) = sync.on_mark_redraw(t0, 0.0155, false);
        assert_eq!(sched0, RedrawSchedule::Request);
        assert!(eff0.request_redraw);
        let _ = sync.on_presented(t0, 0.0158, false);

        // Commit #2 arrives at t = 0.0160 s -> unpauses DisplayLink (Active, dirty = true).
        let (sched1, eff1) = sync.on_mark_redraw(t0, 0.0160, false);
        assert_eq!(sched1, RedrawSchedule::DeferredDisplayLink);
        assert_eq!(eff1.display_link_paused, Some(false));
        assert_eq!(sync.dl_state, DisplayLinkState::Active);
        assert!(sync.dl_dirty);

        // D_1 fires at timestamp = 0.016667 s <= 0.0158 + 0.0015 (0.0173 s):
        // guard MUST skip drawing on D_1 while keeping Active + dirty = true!
        let (vsync_d1, needs_d1) = sync.on_vsync(0.016667, 1.0 / 60.0, true, false, true);
        assert!(
            !vsync_d1.request_redraw,
            "late-arrival guard must skip drawing on D_1 so FIFO depth never exceeds 1"
        );
        assert_eq!(vsync_d1.display_link_paused, None);
        assert!(needs_d1);
        assert_eq!(sync.dl_state, DisplayLinkState::Active);
        assert!(sync.dl_dirty);

        // Exact boundary timestamp == last_present_t + 0.0015 also skips.
        let (vsync_edge, _) = sync.on_vsync(0.0158 + 0.0015, 1.0 / 60.0, true, false, true);
        assert!(!vsync_edge.request_redraw);
        assert_eq!(sync.dl_state, DisplayLinkState::Active);

        // D_2 fires at timestamp = 0.033333 s (> 0.0173 s) -> consumes dirty and draws Frame 1!
        let (vsync_d2, needs_d2) = sync.on_vsync(0.033333, 1.0 / 60.0, true, false, true);
        assert!(vsync_d2.request_redraw);
        assert_eq!(vsync_d2.display_link_paused, None);
        assert!(needs_d2);
        assert!(!sync.dl_dirty);
        assert_eq!(sync.dl_state, DisplayLinkState::Active);
    }

    #[test]
    fn display_link_occlusion_pauses_and_recovery_draws_immediate_frame0() {
        let t0 = Instant::now();
        let mut sync = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);

        // Enter Active via burst.
        let _ = sync.on_mark_redraw(t0, 1.000, false);
        let _ = sync.on_presented(t0, 1.001, false);
        let (_, eff) = sync.on_mark_redraw(t0, 1.005, false);
        assert_eq!(eff.display_link_paused, Some(false));
        assert_eq!(sync.dl_state, DisplayLinkState::Active);

        // Occlusion / 0x0 / acquire_hold pauses link and clears dirty & last_present_t.
        let pause_eff = sync.pause_and_reset();
        assert_eq!(pause_eff.display_link_paused, Some(true));
        assert!(!pause_eff.request_redraw);
        assert_eq!(sync.dl_state, DisplayLinkState::Idle);
        assert!(!sync.dl_dirty);
        assert_eq!(sync.dl_last_present_t, None);

        // Stray VSync arriving while non-renderable or paused never requests redraw.
        let (stray, stray_needs) = sync.on_vsync(1.01667, 1.0 / 60.0, false, true, false);
        assert!(!stray.request_redraw);
        assert!(!stray_needs);

        // Un-occlude / resize / recovery draws immediate unpaced Frame 0.
        sync.clear_phase_anchors();
        let rec = sync.on_mark_unpaced();
        assert!(rec.request_redraw);
        assert_eq!(rec.display_link_paused, None);
    }

    #[test]
    fn display_link_updates_refresh_interval_for_promotion_120hz() {
        let t0 = Instant::now();
        let mut sync = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);
        let _ = sync.on_mark_redraw(t0, 1.0, false);
        let _ = sync.on_presented(t0, 1.001, true);
        assert_eq!(sync.dl_state, DisplayLinkState::Active);

        let (eff, _) = sync.on_vsync(1.008333, 1.0 / 120.0, true, true, false);
        assert!(eff.request_redraw);
        assert!((sync.refresh_interval.as_secs_f64() - (1.0 / 120.0)).abs() < 1e-6);
    }

    #[test]
    fn display_link_unsolicited_present_while_dl_dirty_clears_dirty_and_preserves_in_flight_invariant(
    ) {
        let t0 = Instant::now();
        let mut sync = OutputSyncState::new(OutputSyncMode::DisplayLink, INTERVAL_60);

        // Frame 0 immediate at t = 1.000 s, presented at t = 1.002 s.
        let (sched0, eff0) = sync.on_mark_redraw(t0, 1.000, false);
        assert_eq!(sched0, RedrawSchedule::Request);
        assert!(eff0.request_redraw);
        let (_, needs0) = sync.on_presented(t0, 1.002, false);
        assert!(!needs0);

        // Burst commit #2 at t = 1.005 s -> Active, dl_dirty = true, redraw_deferred = true.
        let (sched1, eff1) = sync.on_mark_redraw(t0, 1.005, false);
        assert_eq!(sched1, RedrawSchedule::DeferredDisplayLink);
        assert_eq!(eff1.display_link_paused, Some(false));
        assert_eq!(sync.dl_state, DisplayLinkState::Active);
        assert!(sync.dl_dirty);
        assert!(sync.redraw_deferred);

        // Unsolicited OS RedrawRequested (expose/space-switch) presents at t = 1.008 s before D_1:
        // must clear dl_dirty and return next_needs = false so `already_in_flight` stays false
        // and D_1 does not paint the already-presented state a second time.
        let (post_eff, next_needs) = sync.on_presented(t0, 1.008, false);
        assert_eq!(post_eff, SyncEffect::default());
        assert!(!next_needs);
        assert!(!sync.dl_dirty);
        assert!(!sync.redraw_deferred);
        assert_eq!(sync.dl_last_present_t, Some(1.008));
        let already_in_flight = next_needs && !sync.redraw_deferred;
        assert!(
            !already_in_flight,
            "unsolicited present while dl_dirty must not leave needs_redraw && !redraw_deferred"
        );

        // Case A: no further damage before D_1 at 1.01667 s -> pauses DisplayLink (0 Hz), no extra draw.
        let mut sync_idle = sync;
        let (vsync_idle, needs_idle) =
            sync_idle.on_vsync(1.01667, 1.0 / 60.0, true, false, next_needs);
        assert!(!vsync_idle.request_redraw);
        assert_eq!(vsync_idle.display_link_paused, Some(true));
        assert!(!needs_idle);
        assert_eq!(sync_idle.dl_state, DisplayLinkState::Idle);

        // Case B: commit #3 arrives at t = 1.010 s after the unsolicited present -> must NOT Skip,
        // must mark dl_dirty = true so D_1 at 1.01667 s (> 1.008 + 0.0015) draws commit #3.
        let (sched3, eff3) = sync.on_mark_redraw(t0, 1.010, already_in_flight);
        assert_eq!(sched3, RedrawSchedule::DeferredDisplayLink);
        assert_eq!(eff3, SyncEffect::default());
        assert!(sync.dl_dirty);
        assert!(sync.redraw_deferred);

        let (vsync_draw, needs_draw) = sync.on_vsync(1.01667, 1.0 / 60.0, true, false, true);
        assert!(vsync_draw.request_redraw);
        assert_eq!(vsync_draw.display_link_paused, None);
        assert!(needs_draw);
        assert!(!sync.dl_dirty);
    }

    #[test]
    fn wayland_frame_rearms_post_present_for_animations_and_never_uses_timer_deadline() {
        let t0 = Instant::now();
        let mut sync = OutputSyncState::new(OutputSyncMode::WaylandFrame, INTERVAL_60);

        let (sched, eff) = sync.on_mark_redraw(t0, 0.0, false);
        assert_eq!(sched, RedrawSchedule::Request);
        assert!(eff.request_redraw);
        sync.on_acquire_completed(t0, Duration::from_millis(12));
        assert_eq!(sync.next_slot, None);

        // Post-present while animating immediately re-arms window.request_redraw() (held by winit
        // until wl_callback.done) and exposes NO timer deadline (stays ControlFlow::Wait).
        let (post_anim, needs_anim) = sync.on_presented(t0, 0.0, true);
        assert!(post_anim.request_redraw);
        assert!(needs_anim);
        assert_eq!(sync.timer_deadline(true, needs_anim), None);

        // Once animation settles, post-present stops re-arming (true 0 Hz).
        let (post_idle, needs_idle) = sync.on_presented(t0, 0.0, false);
        assert!(!post_idle.request_redraw);
        assert!(!needs_idle);
        assert_eq!(sync.timer_deadline(true, needs_idle), None);
    }

    #[test]
    fn timer_paced_is_drift_free_over_30_frames_and_snaps_only_on_vsync_acquire_block() {
        let t0 = Instant::now();
        let refresh = Duration::from_micros(16_667);
        let mut sync = OutputSyncState::new(OutputSyncMode::TimerPaced, refresh);

        // Frame 0 from idle initializes next_slot = t0 + refresh.
        sync.on_acquire_completed(t0, Duration::from_micros(200));
        let mut expected_slot = t0 + refresh;
        assert_eq!(sync.next_slot, Some(expected_slot));

        // 30 consecutive frames with realistic 0..3 ms wakeup jitter and short acquire (< 0.25 * refresh):
        // next_slot advances strictly by `prev + refresh` (ZERO -1 ms drift, ZERO jitter drift!).
        for frame in 1..=30u32 {
            let jitter = Duration::from_micros(u64::from((frame * 379) % 3_000));
            let wake_at = expected_slot + jitter;
            let (_, needs) = sync.on_presented(expected_slot - Duration::from_millis(1), 0.0, true);
            assert!(sync.release_due_timer(wake_at, needs));
            sync.on_acquire_completed(
                wake_at + Duration::from_micros(150),
                Duration::from_micros(150),
            );
            expected_slot += refresh;
            assert_eq!(
                sync.next_slot,
                Some(expected_slot),
                "frame {frame} drifted away from exact t0 + k * refresh"
            );
        }
        assert_eq!(sync.next_slot, Some(t0 + refresh * 31));

        // Now simulate a real VSync acquire block (acquire_ms = 6 ms > 0.25 * 16.667 ms = 4.167 ms):
        // MUST snap next_slot to `acquire_end + refresh`!
        let block_end = expected_slot + Duration::from_millis(6);
        sync.on_acquire_completed(block_end, Duration::from_millis(6));
        assert_eq!(
            sync.next_slot,
            Some(block_end + refresh),
            "acquire > 0.25 * refresh must snap next_slot to acquire_end + refresh"
        );
    }
}
