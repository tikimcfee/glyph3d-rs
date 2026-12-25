//! Swapchain texture acquire classification, output render preflight, bounded retry /
//! acquire-hold transitions, and pre-acquire surface reconfiguration.

use glyph_wm::OutputId;

use crate::app::StageApp;
use crate::screens::{
    log_acquire_event, should_log_timeout_count, AcquireHoldCause, AcquireLogEvent,
};

/// Maximum consecutive bounded reconfigure + redraw retries after
/// `CurrentSurfaceTexture::{Lost, Outdated}` on a renderable output before giving up. Once
/// retries are exhausted, Stage enters `acquire_hold = Some(cause)` (clearing `needs_redraw`,
/// stopping commits from waking the output, and granting nothing) with `reconfigure_before_retry`
/// armed so the next recovery event tries once after reconfiguring the surface.
pub(in crate::app) const MAX_ACQUIRE_RECONFIGURE_RETRIES: u8 = 2;

/// Outcome of attempting to acquire the current swapchain texture for one output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum AcquireOutcome {
    /// Surface lost (`CurrentSurfaceTexture::Lost`): reconfigure and schedule at most
    /// [`MAX_ACQUIRE_RECONFIGURE_RETRIES`] bounded retry redraws while renderable, then enter
    /// `acquire_hold = Some(AcquireHoldCause::Lost)` (0 Hz, terminals suspended via `Op::Suspend`,
    /// `reconfigure_before_retry = true`) if failures persist so a lost surface cannot spin the
    /// loop.
    Lost,
    /// Surface outdated (`CurrentSurfaceTexture::Outdated`): reconfigure and schedule at most
    /// [`MAX_ACQUIRE_RECONFIGURE_RETRIES`] bounded retry redraws while renderable, then enter
    /// `acquire_hold = Some(AcquireHoldCause::Outdated)` (0 Hz, terminals suspended via
    /// `Op::Suspend`, `reconfigure_before_retry = true`) if failures persist so a stale surface
    /// cannot spin.
    Outdated,
    /// Swapchain acquire timed out (`CurrentSurfaceTexture::Timeout`): uses up no retry bound and
    /// NEVER enters `acquire_hold` (G1). On Vulkan/Metal a timeout means the GPU or compositor did
    /// not return a drawable within wgpu's 1 s wait, which passes by itself without sending an OS
    /// event. Stage keeps the output due (`mark_redraw()`), and lets wgpu's 1 s acquire wait pace
    /// retries at ~0 CPU until the GPU responds. Does not consume or reset
    /// `consecutive_acquire_reconfigures` or `acquire_retry_once`.
    Timeout,
    /// Swapchain reported occluded (`CurrentSurfaceTexture::Occluded`): enter
    /// `acquire_hold = Some(AcquireHoldCause::Occluded)` without spinning and suspend its
    /// terminals via `Op::Suspend` (`reconfigure_before_retry = false`, R4) until
    /// `WindowEvent::Occluded(false)` or another recovery event triggers a single retry.
    Occluded,
    /// Swapchain validation error (`CurrentSurfaceTexture::Validation`): immediately enter
    /// `acquire_hold = Some(AcquireHoldCause::Validation)` (0 Hz, terminals suspended via
    /// `Op::Suspend`, `reconfigure_before_retry = true`) without spinning.
    Validation,
}

/// Recovery actions for a failed swapchain texture acquire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct AcquireRecovery {
    pub(in crate::app) reconfigure: bool,
    pub(in crate::app) request_redraw: bool,
}

/// Preflight decision returned by [`begin_output_render`] when an output may proceed into
/// frame preparation and `get_current_texture()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct OutputRenderPreflight {
    /// Whether `render_output` must reconfigure the swapchain surface *before* calling
    /// `get_current_texture()` (recovery retry after an acquire give-up on `Lost`, `Outdated`, or
    /// `Validation`, or a deferred swapchain config update such as `frame_latency` applied while
    /// non-renderable, unless `ScreenSet::resize` already reconfigured the surface).
    pub(in crate::app) reconfigure_before_acquire: bool,
}

/// Classify a `wgpu::Surface::get_current_texture()` result into either a drawable
/// `SurfaceTexture` or a typed [`AcquireOutcome`] for [`StageApp::finish_failed_acquire`].
pub(in crate::app) fn classify_surface_acquire(
    acquired: wgpu::CurrentSurfaceTexture,
) -> Result<wgpu::SurfaceTexture, AcquireOutcome> {
    match acquired {
        wgpu::CurrentSurfaceTexture::Success(tex)
        | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => Ok(tex),
        wgpu::CurrentSurfaceTexture::Lost => Err(AcquireOutcome::Lost),
        wgpu::CurrentSurfaceTexture::Outdated => Err(AcquireOutcome::Outdated),
        wgpu::CurrentSurfaceTexture::Timeout => Err(AcquireOutcome::Timeout),
        wgpu::CurrentSurfaceTexture::Occluded => Err(AcquireOutcome::Occluded),
        wgpu::CurrentSurfaceTexture::Validation => Err(AcquireOutcome::Validation),
    }
}

/// Preflight gate before snapshot and `get_current_texture()`: returns `Some(preflight)` when
/// `state` is visible and non-zero. Returns `None` (and clears `needs_redraw`) when occluded or
/// `0x0` so `defer_paced_anim` is never poisoned and acquire/present are skipped completely.
///
/// While `state.acquire_hold` is `Some(cause)`, Stage never calls `window.request_redraw()`;
/// therefore a `RedrawRequested` arriving here came from the OS/compositor, so preflight releases
/// hold for a single retry (`acquire_retry_once = true`, `reconfigure_before_acquire` set per
/// [`AcquireHoldCause::needs_reconfigure_before_retry`]).
pub(in crate::app) fn begin_output_render(
    state: &mut crate::screens::OutputDrawState,
    logs: &mut Vec<AcquireLogEvent>,
) -> Option<OutputRenderPreflight> {
    if state.occluded || state.inner_size.0 == 0 || state.inner_size.1 == 0 {
        let ended_by = if state.occluded {
            "window_occluded"
        } else {
            "zero_size"
        };
        if let Some(ev) = state.finish_timeout_run(ended_by) {
            logs.push(ev);
        }
        if let Some(ev) = state.reenter_hold_if_retry_armed() {
            logs.push(ev);
        } else {
            state.clear_redraw();
        }
        return None;
    }
    if let Some(ev) = state.arm_os_redraw_recovery_retry() {
        logs.push(ev);
    }
    let reconfigure_before_acquire = std::mem::take(&mut state.reconfigure_before_retry)
        | std::mem::take(&mut state.reconfigure_pending);
    Some(OutputRenderPreflight {
        reconfigure_before_acquire,
    })
}

/// Apply a failed `get_current_texture()` outcome onto `state`, reporting whether to reconfigure
/// and whether to call `window.request_redraw()`.
///
/// - `Timeout` (G1): on a renderable output, increments `consecutive_acquire_timeouts`, emits a
///   doubling-count warning log, keeps the output due (`mark_redraw()`), and NEVER enters hold.
///   On a non-renderable (`0x0`/occluded) output, ends any timeout run, clears `needs_redraw`, and
///   returns `{ reconfigure: false, request_redraw: false }`.
/// - `Lost` / `Outdated`: reconfigures and retries up to [`MAX_ACQUIRE_RECONFIGURE_RETRIES`]
///   times (when not on `acquire_retry_once`), then enters `acquire_hold = Some(cause)` with
///   `reconfigure_before_retry = true`.
/// - `Validation`: immediately enters `acquire_hold = Some(AcquireHoldCause::Validation)` with
///   `reconfigure_before_retry = true`.
/// - `Occluded`: immediately enters `acquire_hold = Some(AcquireHoldCause::Occluded)` with
///   `reconfigure_before_retry = false` (R4).
pub(in crate::app) fn handle_acquire_failure(
    state: &mut crate::screens::OutputDrawState,
    outcome: AcquireOutcome,
    logs: &mut Vec<AcquireLogEvent>,
) -> AcquireRecovery {
    if state.occluded || state.inner_size.0 == 0 || state.inner_size.1 == 0 {
        let ended_by = if state.occluded {
            "window_occluded"
        } else {
            "zero_size"
        };
        if let Some(ev) = state.finish_timeout_run(ended_by) {
            logs.push(ev);
        }
        if let Some(ev) = state.reenter_hold_if_retry_armed() {
            logs.push(ev);
        } else {
            state.clear_redraw();
        }
        return AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        };
    }
    if state.is_acquire_held() {
        if let Some(ev) = state.finish_timeout_run("held") {
            logs.push(ev);
        }
        state.clear_redraw();
        return AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        };
    }
    match outcome {
        AcquireOutcome::Lost | AcquireOutcome::Outdated => {
            state.sync.clear_phase_anchors();
            let cause = match outcome {
                AcquireOutcome::Lost => AcquireHoldCause::Lost,
                AcquireOutcome::Outdated => AcquireHoldCause::Outdated,
                _ => unreachable!(),
            };
            if let Some(ev) = state.finish_timeout_run(cause.as_str()) {
                logs.push(ev);
            }
            if !state.acquire_retry_once
                && state.consecutive_acquire_reconfigures < MAX_ACQUIRE_RECONFIGURE_RETRIES
            {
                state.consecutive_acquire_reconfigures += 1;
                let request_redraw = state.mark_redraw();
                AcquireRecovery {
                    reconfigure: true,
                    request_redraw,
                }
            } else {
                state.consecutive_acquire_reconfigures =
                    state.consecutive_acquire_reconfigures.saturating_add(1);
                if let Some(ev) = state.enter_acquire_hold(cause) {
                    logs.push(ev);
                }
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: false,
                }
            }
        }
        AcquireOutcome::Timeout => {
            state.sync.clear_phase_anchors();
            state.consecutive_acquire_timeouts =
                state.consecutive_acquire_timeouts.saturating_add(1);
            let count = state.consecutive_acquire_timeouts;
            if should_log_timeout_count(count) {
                logs.push(AcquireLogEvent::Timeout {
                    consecutive_timeouts: count,
                });
            }
            let request_redraw = state.mark_redraw();
            AcquireRecovery {
                reconfigure: false,
                request_redraw,
            }
        }
        AcquireOutcome::Occluded => {
            if let Some(ev) = state.finish_timeout_run(AcquireHoldCause::Occluded.as_str()) {
                logs.push(ev);
            }
            if let Some(ev) = state.enter_acquire_hold(AcquireHoldCause::Occluded) {
                logs.push(ev);
            }
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        }
        AcquireOutcome::Validation => {
            if let Some(ev) = state.finish_timeout_run(AcquireHoldCause::Validation.as_str()) {
                logs.push(ev);
            }
            if let Some(ev) = state.enter_acquire_hold(AcquireHoldCause::Validation) {
                logs.push(ev);
            }
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        }
    }
}

impl StageApp {
    /// Preflight gate at the top of [`Self::render_output`]: refreshes `inner_size` from the OS
    /// window when present, returns `None` (and clears `needs_redraw`) when occluded or `0x0`,
    /// and returns `Some(preflight)` when the output may proceed to snapshot +
    /// `get_current_texture()` (including a single OS-redraw retry from `acquire_hold`).
    pub(in crate::app) fn render_output_preflight(
        &mut self,
        output_id: OutputId,
    ) -> Option<OutputRenderPreflight> {
        self.screens.sync_inner_size(output_id);
        let mut logs = Vec::new();
        let preflight = self
            .screens
            .draw_state_mut(output_id)
            .and_then(|state| begin_output_render(state, &mut logs));
        let had_events = !logs.is_empty();
        for ev in logs {
            log_acquire_event(output_id, ev);
        }
        if preflight.is_none() {
            self.screens.sync_output_display_link(output_id);
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
            self.clear_pending_latencies_for_output(output_id);
            self.sync_provider_output_state();
        } else if had_events {
            self.sync_provider_output_state();
        }
        preflight
    }

    /// Reconfigure `output_id`'s swapchain surface and depth target at its current non-zero
    /// physical size.
    fn reconfigure_output_surface(&mut self, output_id: OutputId) {
        if let (Some(gpu), Some(screen)) = (self.gpu.as_ref(), self.screens.get_mut(output_id)) {
            let sz = screen.window.inner_size();
            let (w, h) = if sz.width > 0 && sz.height > 0 {
                (sz.width, sz.height)
            } else {
                screen.physical_size()
            };
            screen.reconfigure(gpu, w, h);
        }
    }

    /// Execute the pre-acquire surface reconfigure when recovering from `acquire_hold` (R2/R4).
    /// Shared by production `render_output` and headless present / acquire-failure test entry
    /// points.
    pub(super) fn apply_pre_acquire_reconfigure(&mut self, output_id: OutputId, reconfigure: bool) {
        if !reconfigure {
            return;
        }
        if let Some(state) = self.screens.draw_state_mut(output_id) {
            state.pre_acquire_reconfigures = state.pre_acquire_reconfigures.wrapping_add(1);
        }
        self.reconfigure_output_surface(output_id);
    }

    /// Complete a failed `get_current_texture()` for `output_id`: applies G1/R1/R2/R4/R5 retry
    /// and acquire-hold transitions onto `OutputDrawState`, logs observability events,
    /// reconfigures or schedules a redraw when appropriate, and suspends providers via
    /// `sync_provider_output_state()` whenever `output_id` becomes non-renderable. Shared by
    /// production `render_output` and headless tests.
    pub(in crate::app) fn finish_failed_acquire(
        &mut self,
        output_id: OutputId,
        outcome: AcquireOutcome,
    ) -> AcquireRecovery {
        self.screens.sync_inner_size(output_id);
        let mut logs = Vec::new();
        let recovery = {
            let Some(state) = self.screens.draw_state_mut(output_id) else {
                return AcquireRecovery {
                    reconfigure: false,
                    request_redraw: false,
                };
            };
            handle_acquire_failure(state, outcome, &mut logs)
        };
        for ev in logs {
            log_acquire_event(output_id, ev);
        }
        self.screens.sync_output_display_link(output_id);
        if !self.screens.is_output_renderable(output_id) {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
            self.clear_pending_latencies_for_output(output_id);
        }
        self.sync_provider_output_state();
        if recovery.reconfigure {
            self.reconfigure_output_surface(output_id);
        }
        if recovery.request_redraw {
            if let Some(screen) = self.screens.get(output_id) {
                screen.window.request_redraw();
            }
        }
        recovery
    }
}
