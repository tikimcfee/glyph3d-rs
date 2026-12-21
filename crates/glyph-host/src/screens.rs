//! Multi-output display host tracking 1..N `winit::window::Window`s, `wgpu::Surface`s,
//! and per-output `Depth32Float` textures on a single shared [`GpuContext`] and
//! [`glyph_compose::StageCompositor`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glam::Vec3;
use glyph_compose::{StageCamera, STAGE_DEPTH_FORMAT};
use glyph_gpu::gpu::GpuContext;
use glyph_wm::OutputId;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{Window, WindowId as WinitWindowId};

use crate::app::HostUserEvent;
use crate::live_config::MacosOptionAsAlt;
pub use crate::output_sync::{
    OutputSyncMode, OutputSyncState, RedrawSchedule, SyncEffect, DEFAULT_REFRESH_INTERVAL,
};

/// Smooth exponential camera convergence rate (1/seconds).
pub const CAMERA_LERP_RATE: f32 = 14.0;
/// Snap threshold for pixel/world-unit camera coordinates (`target.{x,y,z}`, `distance`).
pub const CAMERA_POS_EPS: f32 = 0.25;
/// Snap threshold for unit-scale camera angles and zoom (`zoom`, `yaw`, `pitch`, `fov_y`).
pub const CAMERA_ANGLE_EPS: f32 = 1e-3;

/// Minimum allowed swapchain `desired_maximum_frame_latency`.
pub const MIN_FRAME_LATENCY: u32 = 1;
/// Maximum allowed swapchain `desired_maximum_frame_latency`.
pub const MAX_FRAME_LATENCY: u32 = 3;

/// Clamp a configured `frame_latency` into `1..=3`.
#[must_use]
pub const fn clamp_frame_latency(frame_latency: u32) -> u32 {
    if frame_latency < MIN_FRAME_LATENCY {
        MIN_FRAME_LATENCY
    } else if frame_latency > MAX_FRAME_LATENCY {
        MAX_FRAME_LATENCY
    } else {
        frame_latency
    }
}

/// Build a hardware-vsynced `Fifo` [`wgpu::SurfaceConfiguration`] with
/// `desired_maximum_frame_latency` clamped to `1..=3`.
#[must_use]
pub fn build_surface_config(
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    alpha_mode: wgpu::CompositeAlphaMode,
    frame_latency: u32,
) -> wgpu::SurfaceConfiguration {
    wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        color_space: wgpu::SurfaceColorSpace::Auto,
        width: width.max(1),
        height: height.max(1),
        present_mode: wgpu::PresentMode::Fifo,
        desired_maximum_frame_latency: clamp_frame_latency(frame_latency),
        alpha_mode,
        view_formats: vec![],
    }
}

/// Validate a live-configured camera convergence rate (must be finite and strictly positive).
pub fn validate_camera_lerp_rate(rate: f32) -> Result<(), String> {
    if !rate.is_finite() || rate <= 0.0 {
        return Err(format!(
            "camera_lerp_rate must be finite and > 0 (got {rate})"
        ));
    }
    Ok(())
}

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
/// `tracing` at the [`ScreenSet`] / `StageApp` boundary (R5).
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
        let mut events = [None, None];
        let mut idx = 0;
        let trigger = if scale_changed {
            "scale_factor"
        } else {
            "resize"
        };
        self.inner_size = inner_size;
        if inner_size.0 == 0 || inner_size.1 == 0 {
            let pause_eff = self.sync.pause_and_reset();
            if let Some(ev) = self.finish_timeout_run("zero_size") {
                events[idx] = Some(ev);
                idx += 1;
            }
            if let Some(ev) = self.reenter_hold_if_retry_armed() {
                events[idx] = Some(ev);
            } else {
                self.needs_redraw = false;
            }
            return (pause_eff, events);
        }
        self.sync.clear_phase_anchors();
        if already_reconfigured {
            self.reconfigure_pending = false;
        }
        if self.acquire_hold.is_some() {
            let (redraw, ev) = self.request_acquire_recovery_retry(trigger, already_reconfigured);
            events[idx] = ev;
            return (
                SyncEffect {
                    request_redraw: redraw,
                    ..SyncEffect::default()
                },
                events,
            );
        }
        if already_reconfigured {
            self.reconfigure_before_retry = false;
        }
        if !self.occluded && !self.acquire_retry_once {
            if let Some(ev) = self.finish_timeout_run(trigger) {
                events[idx] = Some(ev);
            }
            self.consecutive_acquire_reconfigures = 0;
        }
        let redraw = self.mark_redraw_unpaced();
        (
            SyncEffect {
                request_redraw: redraw,
                ..SyncEffect::default()
            },
            events,
        )
    }

    /// Update occlusion state (`WindowEvent::Occluded`). Returns `(sync_effect, log_events)`.
    /// Occluding pauses any active `DisplayLink` and clears `dirty`/`last_present_t`; un-occluding
    /// draws an immediate unpaced Frame 0 (or arms a single recovery retry from `acquire_hold`).
    pub fn set_occluded(&mut self, occluded: bool) -> (SyncEffect, [Option<AcquireLogEvent>; 2]) {
        let mut events = [None, None];
        let mut idx = 0;
        self.occluded = occluded;
        if occluded {
            let pause_eff = self.sync.pause_and_reset();
            if let Some(ev) = self.finish_timeout_run("window_occluded") {
                events[idx] = Some(ev);
                idx += 1;
            }
            if let Some(ev) = self.reenter_hold_if_retry_armed() {
                events[idx] = Some(ev);
            } else {
                self.needs_redraw = false;
            }
            (pause_eff, events)
        } else if self.acquire_hold.is_some() {
            self.sync.clear_phase_anchors();
            let (redraw, ev) = self.request_acquire_recovery_retry("unoccluded", false);
            events[idx] = ev;
            (
                SyncEffect {
                    request_redraw: redraw,
                    ..SyncEffect::default()
                },
                events,
            )
        } else if self.acquire_retry_once {
            self.sync.clear_phase_anchors();
            let redraw = self.mark_redraw_unpaced();
            (
                SyncEffect {
                    request_redraw: redraw,
                    ..SyncEffect::default()
                },
                events,
            )
        } else {
            self.sync.clear_phase_anchors();
            if let Some(ev) = self.finish_timeout_run("unoccluded") {
                events[idx] = Some(ev);
            }
            self.consecutive_acquire_reconfigures = 0;
            let redraw = self.mark_redraw_unpaced();
            (
                SyncEffect {
                    request_redraw: redraw,
                    ..SyncEffect::default()
                },
                events,
            )
        }
    }

    /// Clear `needs_redraw` and any deferred redraw flag (called on early returns from
    /// `render_output`). Pauses `DisplayLink` if the output is no longer renderable.
    pub fn clear_redraw(&mut self) {
        self.needs_redraw = false;
        self.sync.redraw_deferred = false;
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
        let mut events = [None, None];
        let mut idx = 0;
        if let Some(ev) = self.finish_timeout_run("presented") {
            events[idx] = Some(ev);
            idx += 1;
        }
        if let Some(cause) = self.acquire_hold.take() {
            events[idx] = Some(AcquireLogEvent::HoldLeft {
                cause,
                trigger: "presented",
            });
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
        (eff, events)
    }

    /// Convenience wrapper for unit tests that only inspect post-present acquire log events.
    #[cfg(test)]
    pub fn note_presented(&mut self) -> [Option<AcquireLogEvent>; 2] {
        self.note_presented_at(Instant::now(), 0.0, false).1
    }
}

/// Per-output swapchain, depth target, display-sync handle, and camera state owned by [`ScreenSet`].
pub struct OutputScreen {
    pub window: Arc<Window>,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub depth_view: wgpu::TextureView,
    pub scale_factor: f32,
    pub logical_size: (f32, f32),
    pub refresh_interval: Duration,
    pub camera: StageCamera,
    pub target_camera: StageCamera,
    pub camera_lerp_rate: f32,
    #[cfg(target_os = "macos")]
    pub display_link: Option<crate::macos_display_link::MacosDisplayLink>,
}

impl OutputScreen {
    /// Physical surface dimensions `(width, height)`.
    #[must_use]
    pub fn physical_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// Reconfigure the surface and rebuild its `Depth32Float` view to match `(width, height)`.
    pub fn reconfigure(&mut self, gpu: &GpuContext, width: u32, height: u32) {
        let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
        let w = width.clamp(1, max_dim);
        let h = height.clamp(1, max_dim);
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&gpu.device, &self.config);
        self.depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, w, h);
        self.logical_size = physical_to_logical((w, h), self.scale_factor);
    }

    /// Advance `camera` smoothly toward `target_camera`; returns `true` if the camera moved.
    pub fn step_camera(&mut self, dt_secs: f32) -> bool {
        smooth_step_camera_with_rate(
            &mut self.camera,
            &self.target_camera,
            dt_secs,
            self.camera_lerp_rate,
        )
    }

    /// Snap `camera` immediately to `target_camera`, eliminating any residual lerp delta.
    pub fn snap_camera(&mut self) -> bool {
        snap_camera_to_target(&mut self.camera, &self.target_camera)
    }

    /// Reset orbit/zoom parameters back to clean defaults for the current logical viewport.
    pub fn reset_camera(&mut self) {
        let proj = self.target_camera.projection;
        let mut reset = default_camera_for_viewport(self.logical_size);
        reset.projection = proj;
        self.target_camera = reset;
    }
}

#[cfg(test)]
struct TestOutputCamera {
    logical_size: (f32, f32),
    camera: StageCamera,
    target_camera: StageCamera,
}

/// Manages 1..N OS windows / `wgpu::Surface`s mapped bidirectionally to [`OutputId`]s.
pub struct ScreenSet {
    screens: HashMap<OutputId, OutputScreen>,
    draw_states: HashMap<OutputId, OutputDrawState>,
    by_window: HashMap<WinitWindowId, OutputId>,
    preferred_format: Option<wgpu::TextureFormat>,
    camera_lerp_rate: f32,
    frame_latency: u32,
    /// Scoped tick timestamp active during `StageApp::tick_frame(now)` so all paced
    /// `mark_redraw` calls inside a tick share `now` deterministically without extra syscalls.
    tick_now: Option<Instant>,
    #[cfg(not(target_os = "macos"))]
    media_epoch: Instant,
    #[cfg(test)]
    test_media_origin: Option<Instant>,
    #[cfg(test)]
    test_cameras: HashMap<OutputId, TestOutputCamera>,
    #[cfg(target_os = "macos")]
    macos_option_as_alt: MacosOptionAsAlt,
    #[cfg(target_os = "macos")]
    event_loop_proxy: Option<EventLoopProxy<HostUserEvent>>,
}

impl Default for ScreenSet {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenSet {
    #[must_use]
    pub fn new() -> Self {
        Self {
            screens: HashMap::new(),
            draw_states: HashMap::new(),
            by_window: HashMap::new(),
            preferred_format: None,
            camera_lerp_rate: CAMERA_LERP_RATE,
            frame_latency: clamp_frame_latency(glyph_config::settings().gpu.frame_latency()),
            tick_now: None,
            #[cfg(not(target_os = "macos"))]
            media_epoch: Instant::now(),
            #[cfg(test)]
            test_media_origin: None,
            #[cfg(test)]
            test_cameras: HashMap::new(),
            #[cfg(target_os = "macos")]
            macos_option_as_alt: MacosOptionAsAlt::Both,
            #[cfg(target_os = "macos")]
            event_loop_proxy: None,
        }
    }

    /// Provide the live `EventLoopProxy<HostUserEvent>` used by macOS 14+ `CADisplayLink`
    /// callbacks to deliver [`HostUserEvent::Vsync`] events without re-entrancy.
    pub fn set_event_loop_proxy(&mut self, proxy: EventLoopProxy<HostUserEvent>) {
        #[cfg(target_os = "macos")]
        {
            self.event_loop_proxy = Some(proxy);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = proxy;
        }
    }

    fn media_time_for(&self, now: Instant) -> f64 {
        #[cfg(test)]
        if let Some(origin) = self.test_media_origin {
            return now.saturating_duration_since(origin).as_secs_f64();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = now;
            crate::macos_display_link::current_media_time_secs()
        }
        #[cfg(not(target_os = "macos"))]
        {
            now.saturating_duration_since(self.media_epoch)
                .as_secs_f64()
        }
    }

    fn apply_sync_effect(&self, output_id: OutputId, effect: SyncEffect) {
        if let Some(screen) = self.screens.get(&output_id) {
            #[cfg(target_os = "macos")]
            if let Some(paused) = effect.display_link_paused {
                if let Some(link) = screen.display_link.as_ref() {
                    link.set_paused(paused);
                }
            }
            if effect.request_redraw {
                screen.window.request_redraw();
            }
        }
    }

    /// Synchronize `output_id`'s hardware `CADisplayLink` paused state with its
    /// [`OutputSyncState`] (no-op on non-macOS or outputs without a display link).
    pub fn sync_output_display_link(&self, output_id: OutputId) {
        #[cfg(target_os = "macos")]
        if let (Some(screen), Some(state)) = (
            self.screens.get(&output_id),
            self.draw_states.get(&output_id),
        ) {
            if let Some(link) = screen.display_link.as_ref() {
                link.set_paused(state.sync.is_display_link_paused());
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = output_id;
        }
    }

    /// Active clamped swapchain `desired_maximum_frame_latency` (`1..=3`) applied to open and
    /// newly created outputs.
    #[cfg(test)]
    #[must_use]
    pub const fn frame_latency(&self) -> u32 {
        self.frame_latency
    }

    /// Update `desired_maximum_frame_latency` (`1..=3`) for future and live outputs.
    ///
    /// Always updates `screen.config.desired_maximum_frame_latency` and clears `state.next_slot`.
    /// Calls `screen.surface.configure` only on renderable outputs whose live `window.inner_size()`
    /// and `screen.config` dimensions are both non-zero; skipped outputs (`0x0`/minimized,
    /// occluded, or `acquire_hold`) latch `reconfigure_pending` on their [`OutputDrawState`] so
    /// `ScreenSet::resize` or `begin_output_render` reconfigures the swapchain once renderable
    /// again. Returns `true` when the clamped value changed.
    pub fn set_frame_latency(&mut self, gpu: Option<&GpuContext>, frame_latency: u32) -> bool {
        let clamped = clamp_frame_latency(frame_latency);
        if self.frame_latency == clamped {
            return false;
        }
        self.frame_latency = clamped;
        for (output_id, screen) in &mut self.screens {
            screen.config.desired_maximum_frame_latency = clamped;
            let live_size = screen.window.inner_size();
            let config_size = (screen.config.width, screen.config.height);
            let configure_now = self.draw_states.get_mut(output_id).is_some_and(|state| {
                state.apply_surface_config_update(
                    (live_size.width, live_size.height),
                    config_size,
                    gpu.is_some(),
                )
            });
            if configure_now {
                if let Some(gpu) = gpu {
                    screen.surface.configure(&gpu.device, &screen.config);
                }
            }
        }
        #[cfg(test)]
        for (output_id, state) in &mut self.draw_states {
            if !self.screens.contains_key(output_id) {
                let size = state.inner_size;
                let _ = state.apply_surface_config_update(size, size, gpu.is_some());
            }
        }
        true
    }

    /// Override the clock read by [`Self::mark_redraw`] / [`Self::mark_redraw_all`] for the
    /// duration of one `tick_frame(now)`.
    pub fn set_tick_now(&mut self, now: Option<Instant>) {
        self.tick_now = now;
    }

    fn current_now(&self) -> Instant {
        self.tick_now.unwrap_or_else(Instant::now)
    }

    /// Surface color format shared across outputs (determined by the first created window).
    #[must_use]
    pub fn preferred_format(&self) -> Option<wgpu::TextureFormat> {
        self.preferred_format
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.screens.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.screens.is_empty()
    }

    /// Create a new OS window + `wgpu::Surface` + `Depth32Float` target bound to `output_id`.
    pub fn open_output(
        &mut self,
        event_loop: &ActiveEventLoop,
        gpu: &GpuContext,
        output_id: OutputId,
        title: &str,
        logical_size: (u32, u32),
        initial_camera: StageCamera,
    ) -> Result<(WinitWindowId, (f32, f32), f32, wgpu::TextureFormat), String> {
        let attrs = Window::default_attributes()
            .with_title(title)
            .with_inner_size(LogicalSize::new(
                f64::from(logical_size.0.max(320)),
                f64::from(logical_size.1.max(240)),
            ));
        #[cfg(target_os = "macos")]
        let attrs = {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attrs
                .with_titlebar_transparent(true)
                .with_title_hidden(true)
                .with_fullsize_content_view(true)
        };
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| format!("failed to create output window {title:?}: {e}"))?,
        );
        window.set_ime_allowed(true);
        #[cfg(target_os = "macos")]
        apply_macos_option_as_alt(&window, self.macos_option_as_alt);

        let surface = gpu
            .instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| format!("failed to create wgpu surface for {title:?}: {e}"))?;

        let caps = surface.get_capabilities(&gpu.adapter);
        if caps.formats.is_empty() {
            return Err(format!("adapter reports no surface formats for {title:?}"));
        }

        let format = pick_surface_format(&caps.formats, self.preferred_format);
        if self.preferred_format.is_none() {
            self.preferred_format = Some(format);
        }

        let phys = window.inner_size();
        let width = phys.width.max(1);
        let height = phys.height.max(1);
        let scale_factor = (window.scale_factor() as f32).max(0.25);

        let config = build_surface_config(
            format,
            width,
            height,
            caps.alpha_modes[0],
            self.frame_latency,
        );
        surface.configure(&gpu.device, &config);

        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, width, height);
        let actual_logical = physical_to_logical((width, height), scale_factor);
        let refresh_interval = query_window_refresh_interval(&window);
        #[cfg(target_os = "macos")]
        let display_link = self.event_loop_proxy.as_ref().and_then(|proxy| {
            crate::macos_display_link::MacosDisplayLink::new(&window, output_id, proxy.clone())
        });
        #[cfg(target_os = "macos")]
        let sync_mode = if display_link.is_some() {
            OutputSyncMode::DisplayLink
        } else {
            OutputSyncMode::TimerPaced
        };
        #[cfg(not(target_os = "macos"))]
        let sync_mode = select_non_macos_sync_mode(&window);
        let win_id = window.id();

        let screen = OutputScreen {
            window,
            surface,
            config,
            depth_view,
            scale_factor,
            logical_size: actual_logical,
            refresh_interval,
            camera: initial_camera,
            target_camera: initial_camera,
            camera_lerp_rate: self.camera_lerp_rate,
            #[cfg(target_os = "macos")]
            display_link,
        };

        self.by_window.insert(win_id, output_id);
        self.screens.insert(output_id, screen);
        self.draw_states.insert(
            output_id,
            OutputDrawState::new_with_sync((phys.width, phys.height), refresh_interval, sync_mode),
        );

        Ok((win_id, actual_logical, scale_factor, format))
    }

    /// Resize one output's swapchain and depth buffer, taking a new scale factor when it has
    /// one (a window moved to a monitor of another DPI). A zero size (minimized) only records
    /// the scale, pauses any active `DisplayLink`, and clears any pending redraw. Returns
    /// the output, its logical size and its scale.
    pub fn resize(
        &mut self,
        gpu: &GpuContext,
        window_id: WinitWindowId,
        new_size: PhysicalSize<u32>,
        scale_factor: Option<f64>,
    ) -> Option<(OutputId, (f32, f32), f32)> {
        let output_id = *self.by_window.get(&window_id)?;
        let refresh_interval = {
            let screen = self.screens.get_mut(&output_id)?;
            let refresh = query_window_refresh_interval(&screen.window);
            screen.refresh_interval = refresh;
            if let Some(scale) = scale_factor {
                screen.scale_factor = (scale as f32).max(0.25);
            }
            refresh
        };
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.sync.set_refresh_interval(refresh_interval);
        }
        let scale_changed = scale_factor.is_some();
        if new_size.width == 0 || new_size.height == 0 {
            self.note_output_resized(
                output_id,
                (new_size.width, new_size.height),
                scale_changed,
                false,
            );
            return None;
        }
        let screen = self.screens.get_mut(&output_id)?;
        screen.reconfigure(gpu, new_size.width, new_size.height);
        let logical = screen.logical_size;
        let scale = screen.scale_factor;
        // `screen.reconfigure` just reconfigured the swapchain at `(width, height)`, so avoid a
        // redundant second pre-acquire reconfigure on a held output (R4).
        self.note_output_resized(
            output_id,
            (new_size.width, new_size.height),
            scale_changed,
            true,
        );
        Some((output_id, logical, scale))
    }

    /// Re-query `output_id`'s monitor refresh rate (called on `WindowEvent::Moved` when a window
    /// may have moved onto a monitor with a different refresh rate).
    pub fn refresh_output_rate(&mut self, output_id: OutputId) {
        let Some(screen) = self.screens.get_mut(&output_id) else {
            return;
        };
        let refresh = query_window_refresh_interval(&screen.window);
        if screen.refresh_interval != refresh {
            screen.refresh_interval = refresh;
            if let Some(state) = self.draw_states.get_mut(&output_id) {
                state.sync.set_refresh_interval(refresh);
            }
        }
    }

    /// Cached display refresh interval for `output_id` (zero OS queries).
    #[must_use]
    pub fn output_refresh_interval(&self, output_id: OutputId) -> Duration {
        self.draw_states
            .get(&output_id)
            .map_or(DEFAULT_REFRESH_INTERVAL, |s| s.sync.refresh_interval)
    }

    /// Update `output_id`'s draw state for a resize or scale-factor change and apply the resulting
    /// [`SyncEffect`] (pausing `DisplayLink` on `0x0`, or requesting immediate Frame 0 on recovery).
    /// Shared by [`Self::resize`] and headless tests.
    pub fn note_output_resized(
        &mut self,
        output_id: OutputId,
        inner_size: (u32, u32),
        scale_changed: bool,
        already_reconfigured: bool,
    ) -> bool {
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return false;
        };
        let (eff, events) = state.on_resized(inner_size, scale_changed, already_reconfigured);
        for ev in events.into_iter().flatten() {
            log_acquire_event(output_id, ev);
        }
        self.apply_sync_effect(output_id, eff);
        eff.request_redraw
    }

    /// Remove and drop an OS window + surface (invalidating any macOS `CADisplayLink` first),
    /// returning its [`OutputId`].
    pub fn close_window(&mut self, window_id: WinitWindowId) -> Option<OutputId> {
        let output_id = self.by_window.remove(&window_id)?;
        #[cfg(target_os = "macos")]
        if let Some(screen) = self.screens.get(&output_id) {
            if let Some(link) = screen.display_link.as_ref() {
                link.invalidate();
            }
        }
        self.screens.remove(&output_id);
        self.draw_states.remove(&output_id);
        Some(output_id)
    }

    /// Drop every OS window and GPU swapchain surface (invalidating every macOS `CADisplayLink`
    /// before winit tears down the display connection during `ApplicationHandler::exiting`).
    pub fn clear(&mut self) {
        #[cfg(target_os = "macos")]
        for screen in self.screens.values() {
            if let Some(link) = screen.display_link.as_ref() {
                link.invalidate();
            }
        }
        self.by_window.clear();
        self.screens.clear();
        self.draw_states.clear();
    }

    #[must_use]
    pub fn output_for_window(&self, window_id: WinitWindowId) -> Option<OutputId> {
        self.by_window.get(&window_id).copied()
    }

    #[must_use]
    pub fn get(&self, output_id: OutputId) -> Option<&OutputScreen> {
        self.screens.get(&output_id)
    }

    pub fn get_mut(&mut self, output_id: OutputId) -> Option<&mut OutputScreen> {
        self.screens.get_mut(&output_id)
    }

    #[must_use]
    pub fn get_by_window(&self, window_id: WinitWindowId) -> Option<&OutputScreen> {
        let id = self.output_for_window(window_id)?;
        self.screens.get(&id)
    }

    pub fn output_ids(&self) -> Vec<OutputId> {
        #[cfg(not(test))]
        {
            self.screens.keys().copied().collect()
        }
        #[cfg(test)]
        {
            let mut ids: Vec<OutputId> = self.screens.keys().copied().collect();
            for &id in self.test_cameras.keys() {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            ids
        }
    }

    /// All tracked outputs across both live OS windows and headless test outputs.
    pub fn tracked_output_ids(&self) -> Vec<OutputId> {
        self.draw_states.keys().copied().collect()
    }

    /// Refresh `output_id`'s cached `inner_size` from its live OS window when present.
    pub fn sync_inner_size(&mut self, output_id: OutputId) {
        if let (Some(screen), Some(state)) = (
            self.screens.get(&output_id),
            self.draw_states.get_mut(&output_id),
        ) {
            let sz = screen.window.inner_size();
            state.inner_size = (sz.width, sz.height);
        }
    }

    pub fn draw_state_mut(&mut self, output_id: OutputId) -> Option<&mut OutputDrawState> {
        self.draw_states.get_mut(&output_id)
    }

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
    /// [`OutputSyncState`].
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

    /// Schedule an animation redraw on `output_id` at `now` unified with [`OutputSyncState`].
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
    /// display link according to [`OutputSyncState::on_vsync`]. Returns `true` if a redraw was
    /// requested.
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
        let refreshed = state.sync.refresh_interval;
        if let Some(screen) = self.screens.get_mut(&output_id) {
            screen.refresh_interval = refreshed;
        }
        self.apply_sync_effect(output_id, eff);
        eff.request_redraw
    }

    /// Schedule an event-driven redraw on every open output through [`OutputSyncState`].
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
    /// [`OutputSyncState::on_presented`] (Wayland animation re-arm, DisplayLink `last_present_t` /
    /// unpause, or TimerPaced animation slot defer).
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

    /// Read `(logical_size, &target_camera)` for `output_id` (including headless test cameras).
    #[must_use]
    pub fn camera_target_info(&self, output_id: OutputId) -> Option<((f32, f32), &StageCamera)> {
        if let Some(screen) = self.screens.get(&output_id) {
            return Some((screen.logical_size, &screen.target_camera));
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get(&output_id) {
            return Some((tc.logical_size, &tc.target_camera));
        }
        None
    }

    /// Mutable access to `output_id`'s `target_camera` (including headless test cameras).
    pub fn target_camera_mut(&mut self, output_id: OutputId) -> Option<&mut StageCamera> {
        if let Some(screen) = self.screens.get_mut(&output_id) {
            return Some(&mut screen.target_camera);
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get_mut(&output_id) {
            return Some(&mut tc.target_camera);
        }
        None
    }

    /// Whether `output_id`'s camera currently differs from its `target_camera`.
    #[must_use]
    pub fn camera_needs_step(&self, output_id: OutputId) -> bool {
        if let Some(screen) = self.screens.get(&output_id) {
            return camera_needs_step_pair(&screen.camera, &screen.target_camera);
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get(&output_id) {
            return camera_needs_step_pair(&tc.camera, &tc.target_camera);
        }
        false
    }

    /// Advance `output_id`'s camera smoothly toward `target_camera` without requesting an extra
    /// redraw (called right before rendering `output_id`).
    pub fn step_camera_without_redraw(&mut self, output_id: OutputId, dt_secs: f32) -> bool {
        let screen_moved = self
            .screens
            .get_mut(&output_id)
            .is_some_and(|s| s.step_camera(dt_secs));
        #[cfg(test)]
        let moved = if screen_moved {
            true
        } else {
            let rate = self.camera_lerp_rate;
            self.test_cameras.get_mut(&output_id).is_some_and(|tc| {
                smooth_step_camera_with_rate(&mut tc.camera, &tc.target_camera, dt_secs, rate)
            })
        };
        #[cfg(not(test))]
        let moved = screen_moved;
        moved
    }

    /// Snap `output_id`'s camera to `target_camera` without requesting an extra redraw.
    pub fn snap_camera_without_redraw(&mut self, output_id: OutputId) -> bool {
        let screen_moved = self
            .screens
            .get_mut(&output_id)
            .is_some_and(OutputScreen::snap_camera);
        #[cfg(test)]
        let moved = if screen_moved {
            true
        } else {
            self.test_cameras
                .get_mut(&output_id)
                .is_some_and(|tc| snap_camera_to_target(&mut tc.camera, &tc.target_camera))
        };
        #[cfg(not(test))]
        let moved = screen_moved;
        moved
    }

    /// Advance `output_id`'s camera smoothly toward `target_camera`; marks ONLY `output_id`
    /// dirty if it moved.
    #[cfg(test)]
    pub fn step_camera(&mut self, output_id: OutputId, dt_secs: f32) -> bool {
        let moved = self.step_camera_without_redraw(output_id, dt_secs);
        if moved {
            self.mark_redraw(output_id);
        }
        moved
    }

    /// Snap `output_id`'s camera to `target_camera`; marks ONLY `output_id` dirty if it moved.
    pub fn snap_camera(&mut self, output_id: OutputId) -> bool {
        let moved = self.snap_camera_without_redraw(output_id);
        if moved {
            self.mark_redraw(output_id);
        }
        moved
    }

    /// Reset `output_id`'s camera target to defaults and mark ONLY `output_id` dirty.
    pub fn reset_camera(&mut self, output_id: OutputId) {
        if let Some(screen) = self.screens.get_mut(&output_id) {
            screen.reset_camera();
            self.mark_redraw(output_id);
        }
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

    /// Opt a headless test output into real `target_camera` / `camera` tracking so OS-resize
    /// camera snap tests exercise the production `sync_output_camera_target` + `snap_camera` path.
    #[cfg(test)]
    pub fn register_test_camera(&mut self, output_id: OutputId, logical_size: (f32, f32)) {
        let cam = default_camera_for_viewport(logical_size);
        self.test_cameras.insert(
            output_id,
            TestOutputCamera {
                logical_size,
                camera: cam,
                target_camera: cam,
            },
        );
    }

    #[cfg(test)]
    pub fn update_test_camera_size(&mut self, output_id: OutputId, logical_size: (f32, f32)) {
        if let Some(tc) = self.test_cameras.get_mut(&output_id) {
            tc.logical_size = logical_size;
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn test_camera(&self, output_id: OutputId) -> Option<(StageCamera, StageCamera)> {
        self.test_cameras
            .get(&output_id)
            .map(|tc| (tc.camera, tc.target_camera))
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

    /// Shortest cached display refresh interval across open outputs (`30–360 Hz`; defaults to
    /// [`DEFAULT_REFRESH_INTERVAL`] = 60 Hz when no outputs are open or refresh rate is unknown).
    /// Reads per-output cached intervals without querying `Window::current_monitor()` per wake.
    #[must_use]
    pub fn min_frame_interval(&self) -> Duration {
        self.draw_states
            .values()
            .map(|s| s.sync.refresh_interval)
            .min()
            .unwrap_or(DEFAULT_REFRESH_INTERVAL)
    }

    /// Update the smooth camera convergence rate on every live output (and future outputs).
    pub fn set_camera_lerp_rate(&mut self, rate: f32) -> Result<(), String> {
        validate_camera_lerp_rate(rate)?;
        self.camera_lerp_rate = rate;
        for screen in self.screens.values_mut() {
            screen.camera_lerp_rate = rate;
        }
        Ok(())
    }

    /// Synchronize macOS `OptionAsAlt` across every Stage OS window (no-op on non-macOS).
    /// Call with [`MacosOptionAsAlt::None`] while a Stage UI text box has focus so macOS dead
    /// keys and composed symbols remain usable in search inputs and the command palette.
    pub fn sync_macos_option_as_alt(&mut self, mode: MacosOptionAsAlt) {
        #[cfg(target_os = "macos")]
        {
            if self.macos_option_as_alt == mode {
                return;
            }
            self.macos_option_as_alt = mode;
            for screen in self.screens.values() {
                apply_macos_option_as_alt(&screen.window, mode);
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = mode;
        }
    }
}

#[cfg(target_os = "macos")]
fn apply_macos_option_as_alt(window: &Window, mode: MacosOptionAsAlt) {
    use winit::platform::macos::{OptionAsAlt as WinitOptAlt, WindowExtMacOS};
    let want = match mode {
        MacosOptionAsAlt::Both => WinitOptAlt::Both,
        MacosOptionAsAlt::Left => WinitOptAlt::OnlyLeft,
        MacosOptionAsAlt::Right => WinitOptAlt::OnlyRight,
        MacosOptionAsAlt::None => WinitOptAlt::None,
    };
    window.set_option_as_alt(want);
}

/// Convert physical pixel size to logical coordinates using `scale_factor`.
#[must_use]
pub fn physical_to_logical(physical: (u32, u32), scale_factor: f32) -> (f32, f32) {
    let s = scale_factor.max(0.25);
    (physical.0 as f32 / s, physical.1 as f32 / s)
}

/// Build the default centered orthographic camera for a logical viewport `(w, h)`.
#[must_use]
pub fn default_camera_for_viewport(logical_size: (f32, f32)) -> StageCamera {
    StageCamera {
        target: Vec3::new(logical_size.0 * 0.5, -logical_size.1 * 0.5, 0.0),
        ..StageCamera::default()
    }
}

/// Choose a surface format matching `preferred` when supported, else first sRGB format.
#[must_use]
pub fn pick_surface_format(
    offered: &[wgpu::TextureFormat],
    preferred: Option<wgpu::TextureFormat>,
) -> wgpu::TextureFormat {
    if let Some(pref) = preferred {
        if offered.contains(&pref) {
            return pref;
        }
    }
    offered
        .iter()
        .copied()
        .find(|f| f.is_srgb())
        .unwrap_or(offered[0])
}

/// Immediately snap `cur` to `target`, returning `true` if any camera parameter changed.
pub fn snap_camera_to_target(cur: &mut StageCamera, target: &StageCamera) -> bool {
    if *cur == *target {
        return false;
    }
    *cur = *target;
    true
}

/// Query `window`'s current monitor refresh interval, clamped to 30–360 Hz (60 Hz fallback).
fn query_window_refresh_interval(window: &Window) -> Duration {
    let mhz = window
        .current_monitor()
        .and_then(|m| m.refresh_rate_millihertz());
    frame_interval_from_millihertz(mhz)
}

/// Select the [`OutputSyncMode`] on non-macOS hosts from `window`'s raw window handle:
/// - **Wayland**: [`OutputSyncMode::WaylandFrame`] (winit paces `RedrawRequested` behind
///   `wl_surface.frame` armed by `pre_present_notify()`).
/// - **X11 (`Xlib`/`Xcb`) and all other backends**: [`OutputSyncMode::TimerPaced`].
#[cfg(not(target_os = "macos"))]
fn select_non_macos_sync_mode(window: &Window) -> OutputSyncMode {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Wayland(_)) => OutputSyncMode::WaylandFrame,
        _ => OutputSyncMode::TimerPaced,
    }
}

fn camera_needs_step_pair(cur: &StageCamera, target: &StageCamera) -> bool {
    let f_diff = |a: f32, b: f32| b.is_finite() && (!a.is_finite() || a != b);
    cur.projection != target.projection
        || f_diff(cur.target.x, target.target.x)
        || f_diff(cur.target.y, target.target.y)
        || f_diff(cur.target.z, target.target.z)
        || f_diff(cur.zoom, target.zoom)
        || f_diff(cur.yaw, target.yaw)
        || f_diff(cur.pitch, target.pitch)
        || f_diff(cur.distance, target.distance)
        || f_diff(cur.fov_y, target.fov_y)
        || f_diff(cur.near, target.near)
        || f_diff(cur.far, target.far)
}

/// Convert an optional monitor refresh rate in millihertz into a clamped frame interval
/// (`30–360 Hz`, defaulting to [`DEFAULT_REFRESH_INTERVAL`] = 60 Hz when unavailable).
#[must_use]
pub(crate) fn frame_interval_from_millihertz(mhz: Option<u32>) -> Duration {
    match mhz.filter(|&v| v > 0) {
        Some(raw) => {
            let clamped = u64::from(raw.clamp(30_000, 360_000));
            Duration::from_nanos(1_000_000_000_000 / clamped)
        }
        None => DEFAULT_REFRESH_INTERVAL,
    }
}

/// Exponentially interpolate `cur` toward `target` over `dt_secs` with an explicit convergence
/// `rate` (1/seconds); returns `true` while moving.
pub fn smooth_step_camera_with_rate(
    cur: &mut StageCamera,
    target: &StageCamera,
    dt_secs: f32,
    rate: f32,
) -> bool {
    let mut changed = false;
    if cur.projection != target.projection {
        cur.projection = target.projection;
        changed = true;
    }
    let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
        dt_secs.min(0.1)
    } else {
        0.0
    };
    let effective_rate = if rate.is_finite() && rate > 0.0 {
        rate
    } else {
        CAMERA_LERP_RATE
    };
    let alpha = 1.0 - (-effective_rate * dt).exp();

    let lerp_f32 = |a: &mut f32, b: f32, eps: f32, flag: &mut bool| {
        if !b.is_finite() {
            return;
        }
        if !a.is_finite() {
            *a = b;
            *flag = true;
            return;
        }
        let diff = b - *a;
        if diff.abs() <= eps {
            if diff != 0.0 {
                *a = b;
                *flag = true;
            }
        } else {
            let prev = *a;
            let next = prev + diff * alpha;
            // Guard against IEEE-754 f32 ULP stalls where `diff * alpha < 0.5 ULP(prev)` rounds
            // back to `prev` unchanged and would otherwise latch animations forever.
            if (dt > 0.0 && next == prev) || (b - next).abs() <= eps {
                *a = b;
            } else {
                *a = next;
            }
            *flag = true;
        }
    };

    lerp_f32(
        &mut cur.target.x,
        target.target.x,
        CAMERA_POS_EPS,
        &mut changed,
    );
    lerp_f32(
        &mut cur.target.y,
        target.target.y,
        CAMERA_POS_EPS,
        &mut changed,
    );
    lerp_f32(
        &mut cur.target.z,
        target.target.z,
        CAMERA_POS_EPS,
        &mut changed,
    );
    lerp_f32(&mut cur.zoom, target.zoom, CAMERA_ANGLE_EPS, &mut changed);
    lerp_f32(&mut cur.yaw, target.yaw, CAMERA_ANGLE_EPS, &mut changed);
    lerp_f32(&mut cur.pitch, target.pitch, CAMERA_ANGLE_EPS, &mut changed);
    lerp_f32(
        &mut cur.distance,
        target.distance,
        CAMERA_POS_EPS,
        &mut changed,
    );
    lerp_f32(&mut cur.fov_y, target.fov_y, CAMERA_ANGLE_EPS, &mut changed);
    if target.near.is_finite() && cur.near != target.near {
        cur.near = target.near;
        changed = true;
    }
    if target.far.is_finite() && cur.far != target.far {
        cur.far = target.far;
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use glyph_wm::CameraProjection;

    use super::*;

    impl ScreenSet {
        /// Current camera convergence rate applied to all outputs (and future outputs).
        pub(crate) fn camera_lerp_rate(&self) -> f32 {
            self.camera_lerp_rate
        }

        /// Immediately snap every output's camera to its `target_camera`.
        pub(crate) fn snap_all_cameras(&mut self) {
            let ids = self.output_ids();
            for id in ids {
                self.snap_camera(id);
            }
        }
    }

    /// Exponentially interpolate `cur` toward `target` over `dt_secs` using [`CAMERA_LERP_RATE`];
    /// returns `true` while moving.
    pub(crate) fn smooth_step_camera(
        cur: &mut StageCamera,
        target: &StageCamera,
        dt_secs: f32,
    ) -> bool {
        smooth_step_camera_with_rate(cur, target, dt_secs, CAMERA_LERP_RATE)
    }

    #[test]
    fn physical_to_logical_handles_hidpi_and_clamps_scale() {
        assert_eq!(physical_to_logical((3200, 2000), 2.0), (1600.0, 1000.0));
        assert_eq!(physical_to_logical((1600, 1000), 1.0), (1600.0, 1000.0));
        assert_eq!(physical_to_logical((100, 200), 0.0), (400.0, 800.0));
    }

    #[test]
    fn pick_surface_format_prefers_shared_or_srgb() {
        let offered = [
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ];
        assert_eq!(
            pick_surface_format(&offered, None),
            wgpu::TextureFormat::Bgra8UnormSrgb
        );
        assert_eq!(
            pick_surface_format(&offered, Some(wgpu::TextureFormat::Rgba8UnormSrgb)),
            wgpu::TextureFormat::Rgba8UnormSrgb
        );
        assert_eq!(
            pick_surface_format(&offered, Some(wgpu::TextureFormat::Rgba16Float)),
            wgpu::TextureFormat::Bgra8UnormSrgb
        );
    }

    #[test]
    fn smooth_step_camera_converges_and_settles() {
        let mut cur = default_camera_for_viewport((1600.0, 1000.0));
        let mut target = cur;
        target.projection = CameraProjection::Perspective;
        target.target.x += 500.0;
        target.yaw = 0.5;
        target.zoom = 0.55;

        let mut moved_any = false;
        for _ in 0..120 {
            if smooth_step_camera(&mut cur, &target, 1.0 / 60.0) {
                moved_any = true;
            }
        }
        assert!(moved_any);
        assert_eq!(cur.projection, CameraProjection::Perspective);
        assert!((cur.target.x - target.target.x).abs() < 0.01);
        assert!((cur.yaw - target.yaw).abs() < 0.01);
        assert!((cur.zoom - target.zoom).abs() < 0.01);

        // Once settled, further ticks report no movement so idle frames don't spin.
        assert!(!smooth_step_camera(&mut cur, &target, 1.0 / 60.0));
    }

    #[test]
    fn snap_camera_eliminates_residual_lerp_immediately() {
        let mut cur = default_camera_for_viewport((1600.0, 1000.0));
        let mut target = cur;
        target.projection = CameraProjection::Perspective;
        target.target += Vec3::new(320.0, -140.0, -45.0);
        target.zoom = 0.55;
        target.yaw = 0.42;
        target.pitch = -0.35;
        target.distance = 1450.0;

        // Mid-lerp leaves residual delta.
        assert!(smooth_step_camera(&mut cur, &target, 1.0 / 60.0));
        assert_ne!(cur, target);

        // Snap eliminates every residual delta immediately; subsequent step returns false.
        assert!(snap_camera_to_target(&mut cur, &target));
        assert_eq!(cur, target);
        assert!(!snap_camera_to_target(&mut cur, &target));
        assert!(!smooth_step_camera(&mut cur, &target, 1.0 / 60.0));
    }

    #[test]
    fn camera_lerp_rate_validation_and_speed_control() {
        let mut screens = ScreenSet::new();
        assert_eq!(screens.camera_lerp_rate(), CAMERA_LERP_RATE);
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(
                screens.set_camera_lerp_rate(bad).is_err(),
                "expected error for rate={bad}"
            );
        }
        assert_eq!(screens.camera_lerp_rate(), CAMERA_LERP_RATE);
        screens.set_camera_lerp_rate(28.0).expect("valid rate");
        assert_eq!(screens.camera_lerp_rate(), 28.0);
        screens.snap_all_cameras();

        let start = default_camera_for_viewport((1600.0, 1000.0));
        let mut target = start;
        target.target.x += 400.0;

        let mut slow = start;
        let mut fast = start;
        assert!(smooth_step_camera_with_rate(
            &mut slow,
            &target,
            1.0 / 60.0,
            6.0
        ));
        assert!(smooth_step_camera_with_rate(
            &mut fast,
            &target,
            1.0 / 60.0,
            28.0
        ));
        assert!(
            (target.target.x - fast.target.x).abs() < (target.target.x - slow.target.x).abs(),
            "higher lerp rate must advance closer to target in one frame"
        );
    }

    #[test]
    fn smooth_step_camera_converges_without_zeno_stall_at_high_fps() {
        struct Scenario {
            label: &'static str,
            vp: (f32, f32),
            start_x: f32,
            target_x: f32,
            target_dist: f32,
        }
        let scenarios = [
            Scenario {
                label: "1080p",
                vp: (1920.0, 1080.0),
                start_x: 800.0,
                target_x: 960.0,
                target_dist: 1000.0,
            },
            Scenario {
                label: "1440p",
                vp: (2560.0, 1440.0),
                start_x: 1000.0,
                target_x: 1280.0,
                target_dist: 1200.0,
            },
            Scenario {
                label: "4K",
                vp: (3840.0, 2160.0),
                start_x: 1600.0,
                target_x: 1920.0,
                target_dist: 1450.0,
            },
            Scenario {
                label: "3D distance",
                vp: (2560.0, 1440.0),
                start_x: 1280.0,
                target_x: 1280.0,
                target_dist: 1450.0,
            },
            Scenario {
                label: "WS2 x=3840",
                vp: (2560.0, 1440.0),
                start_x: 1280.0,
                target_x: 3840.0,
                target_dist: 1450.0,
            },
        ];
        for &dt in &[0.000_295_f32, 1.0 / 240.0] {
            let max_steps = (2.0 / dt).ceil() as usize;
            for sc in &scenarios {
                let label = sc.label;
                let mut cur = default_camera_for_viewport(sc.vp);
                cur.target.x = sc.start_x;
                cur.distance = 900.0;
                let mut target = cur;
                target.target.x = sc.target_x;
                target.distance = sc.target_dist;
                target.zoom = 0.55;
                target.yaw = 0.35;

                let mut settled = false;
                for _ in 0..max_steps {
                    if !smooth_step_camera_with_rate(&mut cur, &target, dt, CAMERA_LERP_RATE) {
                        settled = true;
                        break;
                    }
                }
                assert!(
                    settled,
                    "camera Zeno-stalled on {label} at dt={dt}s: cur={cur:?} target={target:?}"
                );
                assert_eq!(
                    cur, target,
                    "{label} at dt={dt}s must land exactly on target"
                );
            }
        }
    }

    #[test]
    fn frame_interval_from_millihertz_clamps_and_defaults_to_60hz() {
        assert_eq!(
            frame_interval_from_millihertz(None),
            DEFAULT_REFRESH_INTERVAL
        );
        assert_eq!(
            frame_interval_from_millihertz(Some(0)),
            DEFAULT_REFRESH_INTERVAL
        );
        assert_eq!(
            frame_interval_from_millihertz(Some(60_000)),
            Duration::from_nanos(16_666_666)
        );
        assert_eq!(
            frame_interval_from_millihertz(Some(240_000)),
            Duration::from_nanos(4_166_666)
        );
        // Out-of-range rates clamp to [30 Hz, 360 Hz].
        assert_eq!(
            frame_interval_from_millihertz(Some(10_000)),
            Duration::from_nanos(33_333_333)
        );
        assert_eq!(
            frame_interval_from_millihertz(Some(1_000_000)),
            Duration::from_nanos(2_777_777)
        );
    }

    #[test]
    fn output_draw_state_frame_pacer_gates_releases_and_respects_unpaced_and_occlusion() {
        let t0 = Instant::now();
        let interval_60 = Duration::from_micros(16_667);
        let expected_slot = t0 + interval_60;

        let mut st =
            OutputDrawState::new_with_sync((1280, 800), interval_60, OutputSyncMode::TimerPaced);
        st.note_acquire_completed_at(t0, Duration::from_micros(200));
        let _ = st.note_presented_at(t0, 0.0, false);
        assert_eq!(st.sync.next_slot, Some(expected_slot));
        assert!(!st.needs_redraw);
        assert!(!st.sync.redraw_deferred);

        // Event mark at t0 + 5ms -> Gated(slot), needs_redraw=true, redraw_requests unchanged.
        let t5 = t0 + Duration::from_millis(5);
        assert_eq!(
            st.mark_redraw_at(t5, 0.005).0,
            RedrawSchedule::Gated(expected_slot)
        );
        assert!(st.needs_redraw);
        assert!(st.sync.redraw_deferred);
        assert_eq!(st.redraw_requests, 0);
        assert_eq!(st.sync.gated_redraws, 1);
        assert_eq!(st.deferred_redraw_deadline(), Some(expected_slot));
        assert!(!st.release_due_redraw_at(t5));

        // Release at slot -> requests OS redraw once and clears deferred deadline.
        assert!(st.release_due_redraw_at(expected_slot));
        assert_eq!(st.redraw_requests, 1);
        assert!(st.needs_redraw);
        assert!(!st.sync.redraw_deferred);
        assert_eq!(st.deferred_redraw_deadline(), None);
        assert!(!st.release_due_redraw_at(expected_slot));

        // Unpaced recovery mark bypasses the gate immediately.
        let t1 = expected_slot + Duration::from_millis(1);
        st.note_acquire_completed_at(t1, Duration::from_micros(200));
        let _ = st.note_presented_at(t1, 0.018, false);
        let slot1 = st.sync.next_slot.expect("next slot");
        assert_eq!(
            slot1,
            expected_slot + interval_60,
            "TimerPaced must advance drift-free from prev_slot + refresh"
        );
        assert!(st.mark_redraw_unpaced());
        assert_eq!(st.redraw_requests, 2);
        assert!(st.needs_redraw && !st.sync.redraw_deferred);
        assert_eq!(st.deferred_redraw_deadline(), None);
        assert!(t1 + Duration::from_millis(5) < slot1);

        // Event mark while an unpaced redraw is already in flight coalesces cleanly:
        // returns Skip without deferring or incrementing gated_redraws.
        let gated_before_coalesce = st.sync.gated_redraws;
        let req_before_coalesce = st.redraw_requests;
        assert_eq!(
            st.mark_redraw_at(t1 + Duration::from_millis(5), 0.023).0,
            RedrawSchedule::Skip
        );
        assert!(st.needs_redraw && !st.sync.redraw_deferred);
        assert_eq!(st.sync.gated_redraws, gated_before_coalesce);
        assert_eq!(st.redraw_requests, req_before_coalesce);
        assert_eq!(st.deferred_redraw_deadline(), None);

        // Occluding a deferred output clears needs_redraw, redraw_deferred, and next_slot.
        let t2 = slot1 + Duration::from_millis(2);
        st.note_acquire_completed_at(t2, Duration::from_micros(200));
        let _ = st.note_presented_at(t2, 0.036, false);
        assert!(matches!(
            st.mark_redraw_at(t2 + Duration::from_millis(5), 0.041).0,
            RedrawSchedule::Gated(_)
        ));
        let (occ_eff, _) = st.set_occluded(true);
        assert!(!occ_eff.request_redraw);
        assert!(!st.needs_redraw && !st.sync.redraw_deferred);
        assert_eq!(st.sync.next_slot, None);
        assert_eq!(st.deferred_redraw_deadline(), None);
        assert!(!st.release_due_redraw_at(t2 + Duration::from_secs(1)));

        // WaylandFrame output never gates event marks.
        let mut wl =
            OutputDrawState::new_with_sync((1280, 800), interval_60, OutputSyncMode::WaylandFrame);
        wl.note_acquire_completed_at(t0, Duration::from_micros(200));
        let _ = wl.note_presented_at(t0, 0.0, false);
        assert_eq!(wl.sync.next_slot, None);
        assert_eq!(wl.mark_redraw_at(t5, 0.005).0, RedrawSchedule::Request);
        assert_eq!(wl.redraw_requests, 1);
        assert_eq!(wl.sync.gated_redraws, 0);
    }

    #[test]
    fn surface_config_uses_clamped_frame_latency_and_screen_set_tracks_updates() {
        for (input, expected) in [(0, 1), (1, 1), (2, 2), (3, 3), (4, 3), (99, 3)] {
            let cfg = build_surface_config(
                wgpu::TextureFormat::Bgra8UnormSrgb,
                1280,
                800,
                wgpu::CompositeAlphaMode::Opaque,
                input,
            );
            assert_eq!(cfg.present_mode, wgpu::PresentMode::Fifo);
            assert_eq!(
                cfg.desired_maximum_frame_latency, expected,
                "frame_latency={input} should clamp to {expected}"
            );
        }

        let mut screens = ScreenSet::new();
        assert_eq!(screens.frame_latency(), 2);
        assert!(!screens.set_frame_latency(None, 2));
        assert!(screens.set_frame_latency(None, 1));
        assert_eq!(screens.frame_latency(), 1);
        assert!(
            !screens.set_frame_latency(None, 0),
            "0 clamps to 1 (unchanged)"
        );
        assert!(screens.set_frame_latency(None, 5));
        assert_eq!(screens.frame_latency(), 3);
    }

    #[test]
    fn surface_config_update_defers_non_renderable_outputs_and_clears_on_resize() {
        let t0 = Instant::now();
        let interval = Duration::from_micros(16_667);

        // 1. Renderable output with non-zero live & config sizes configures immediately.
        let mut live =
            OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
        live.note_acquire_completed_at(t0, Duration::from_micros(100));
        live.reconfigure_pending = true;
        assert!(live.apply_surface_config_update((1280, 800), (1280, 800), true));
        assert_eq!(live.sync.next_slot, None);
        assert!(!live.reconfigure_pending);

        // 2. Minimized (`0x0`) live window with stale non-zero `screen.config` MUST defer,
        //    sync `inner_size` to `(0, 0)`, clear `next_slot`, and latch `reconfigure_pending`.
        let mut minimized =
            OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
        minimized.note_acquire_completed_at(t0, Duration::from_micros(100));
        assert!(!minimized.apply_surface_config_update((0, 0), (1280, 800), true));
        assert_eq!(minimized.inner_size, (0, 0));
        assert_eq!(minimized.sync.next_slot, None);
        assert!(minimized.reconfigure_pending);

        // Another 0x0 resize keeps `reconfigure_pending` latched.
        let (eff_zero, _) = minimized.on_resized((0, 0), false, false);
        assert!(!eff_zero.request_redraw);
        assert!(minimized.reconfigure_pending);

        // Non-zero `ScreenSet::resize` (`already_reconfigured = true`) clears `reconfigure_pending`.
        let (eff_restore, _) = minimized.on_resized((1280, 800), false, true);
        assert!(eff_restore.request_redraw);
        assert!(!minimized.reconfigure_pending);

        // 3. Stale `0x0` config dimensions with non-zero live size also defer safely.
        let mut zero_cfg =
            OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
        zero_cfg.note_acquire_completed_at(t0, Duration::from_micros(100));
        assert!(!zero_cfg.apply_surface_config_update((1280, 800), (0, 0), true));
        assert_eq!(zero_cfg.sync.next_slot, None);
        assert!(zero_cfg.reconfigure_pending);

        // 4. Occluded output MUST NOT configure live; preserves `reconfigure_pending` through
        //    un-occlude until `begin_output_render` or `ScreenSet::resize` consumes it.
        let mut occ =
            OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
        occ.note_acquire_completed_at(t0, Duration::from_micros(100));
        let _ = occ.set_occluded(true);
        assert!(!occ.apply_surface_config_update((1280, 800), (1280, 800), true));
        assert_eq!(occ.sync.next_slot, None);
        assert!(occ.reconfigure_pending);
        let (eff_unocc, _) = occ.set_occluded(false);
        assert!(eff_unocc.request_redraw);
        assert!(
            occ.reconfigure_pending,
            "un-occluding must preserve reconfigure_pending for begin_output_render"
        );

        // 5. `acquire_hold = Some(AcquireHoldCause::Occluded)` MUST NOT configure live, and
        //    `reconfigure_pending` must survive `AcquireHoldCause::Occluded` recovery retries
        //    (both `request_acquire_recovery_retry` and `arm_os_redraw_recovery_retry` + mid-retry
        //    re-hold), while clearing on `on_resized(..., already_reconfigured = true)`.
        let mut held =
            OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
        held.note_acquire_completed_at(t0, Duration::from_micros(100));
        let _ = held.enter_acquire_hold(AcquireHoldCause::Occluded);
        assert!(!held.reconfigure_before_retry);
        assert!(!held.apply_surface_config_update((1280, 800), (1280, 800), true));
        assert_eq!(held.sync.next_slot, None);
        assert!(held.reconfigure_pending);

        // Recovery retry via un-occlude / input does NOT clear `reconfigure_pending`.
        let (retry_redraw, _) = held.request_acquire_recovery_retry("input", false);
        assert!(retry_redraw);
        assert!(!held.reconfigure_before_retry);
        assert!(
            held.reconfigure_pending,
            "AcquireHoldCause::Occluded recovery retry must preserve reconfigure_pending"
        );

        // Mid-retry occlusion re-enters `AcquireHoldCause::Occluded` preserving `reconfigure_pending`.
        let _ = held.set_occluded(true);
        assert_eq!(held.acquire_hold, Some(AcquireHoldCause::Occluded));
        assert!(held.reconfigure_pending);
        let _ = held.set_occluded(false);
        assert!(held.acquire_retry_once);
        assert!(held.reconfigure_pending);

        // OS-redraw recovery from `AcquireHoldCause::Occluded` also preserves `reconfigure_pending`.
        let _ = held.enter_acquire_hold(AcquireHoldCause::Occluded);
        assert!(held.arm_os_redraw_recovery_retry().is_some());
        assert!(!held.reconfigure_before_retry);
        assert!(held.reconfigure_pending);

        // Re-entering hold and resizing with `already_reconfigured = true` clears `reconfigure_pending`.
        let _ = held.enter_acquire_hold(AcquireHoldCause::Occluded);
        let (eff_resize, _) = held.on_resized((1440, 900), false, true);
        assert!(eff_resize.request_redraw);
        assert!(!held.reconfigure_before_retry);
        assert!(
            !held.reconfigure_pending,
            "ScreenSet::resize already reconfigured the surface and must clear reconfigure_pending"
        );
    }
}
