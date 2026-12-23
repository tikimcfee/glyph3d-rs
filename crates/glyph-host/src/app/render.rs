//! Drawing a frame: provider pixel uploads, per-output window preparation, render and
//! capture.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glyph_compose::{
    CellSelection, ComposeFrame, HudLayerDraw, StageTarget, SurfaceOverlay, WindowContent,
    WindowDraw,
};
use glyph_live_api::{HookKind, HostSnapshot, PoseOverride};
use glyph_ui::{TitleBarModel, UiDrawList};
use glyph_wm::{CameraProjection, ClipBox, OutputId, WindowId, WorkspaceId};
use term_cells::Screen;

use super::links::rgba_f32_to_u32;
use super::templates::consume_probe_redraw_gate;
use super::terminals::local_terminal_badge_with_view;
use super::{StageApp, MACOS_TRAFFIC_LIGHT_INSET_PX};
use crate::input::HudHitRegion;
use crate::live_config::reject_symlink_leaf;
use crate::metrics::FramePhases;
use crate::providers::HostProvider;
use crate::screens::{
    default_camera_for_viewport, log_acquire_event, should_log_timeout_count, AcquireHoldCause,
    AcquireLogEvent,
};

pub(super) fn verify_capture_target_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("capture path cannot be empty".to_owned());
    }
    let Some(base_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(format!("invalid capture path {}", path.display()));
    };
    if base_name.is_empty() {
        return Err(format!("invalid capture path {}", path.display()));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        local_sock::ensure_trusted_output_parent(parent, "capture")?;
    }
    reject_symlink_leaf(path, "capture")
}

pub(super) fn write_png_atomic(
    path: &Path,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Result<u64, String> {
    verify_capture_target_path(path)?;
    let img = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| format!("RGBA readback size mismatch for {width}x{height}"))?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    img.write_to(&mut encoded, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    let bytes = encoded.into_inner();
    local_sock::write_atomic(path, &bytes)
        .map_err(|e| format!("failed writing capture {}: {e}", path.display()))?;
    Ok(bytes.len() as u64)
}

/// One rendered HUD layer ready for composition and hit-region sharing.
pub(super) type BuiltHudLayer = (glyph_wm::LayerSurfaceId, glyph_wm::Rect2D, Arc<UiDrawList>);

/// Output of the shared preflight + presentation forward pass prelude executed by `render_output`
/// and headless present / acquire-failure test entry points.
struct PreparedOutputFrame {
    prepared: Vec<PreparedWindow>,
    world_active: bool,
    built_huds: Vec<BuiltHudLayer>,
    elapsed: f32,
    hud_build_ms: f64,
    reconfigure_before_acquire: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TitleBarCacheKey {
    surface_id: u64,
    title: String,
    app_id: String,
    focused: bool,
    urgent: bool,
    width_bits: u32,
    leading_inset_bits: u32,
    tabs: Vec<(u64, String, bool)>,
    fleet_gen: u64,
    config_gen: u64,
    plugin_gen: u64,
}

/// Per-window cached title-bar `Arc<UiDrawList>` keyed by exact visual inputs.
#[derive(Clone, Debug)]
pub(super) struct CachedTitleBar {
    key: TitleBarCacheKey,
    pub(super) draw_list: Arc<UiDrawList>,
}

pub(super) struct PreparedWindow {
    pub(super) id: WindowId,
    pub(super) transform: glyph_wm::Transform3D,
    pub(super) bounds: glyph_wm::Bounds3D,
    pub(super) clip: Option<glyph_wm::ClipBox>,
    pub(super) focused: bool,
    pub(super) urgent: bool,
    pub(super) kill_arm_progress: f32,
    pub(super) fullscreen: bool,
    pub(super) opacity: f32,
    pub(super) title_bar: Arc<UiDrawList>,
    pub(super) screen: Option<(Arc<Screen>, (f32, f32))>,
    pub(super) selection: Option<CellSelection>,
    pub(super) texture: Option<glyph_port::ExternalTextureDesc>,
    pub(super) src_rect: Option<[f32; 4]>,
    pub(super) overlays: Vec<SurfaceOverlay>,
    pub(super) label: String,
}

/// Whether a 3D repo scene is open among `providers`. Its text is laid out against the shared
/// glyph atlas's slot numbers, and replacing the atlas means loading it again.
fn repo_scene_open(
    providers: &std::collections::HashMap<glyph_wm::SurfaceId, HostProvider>,
) -> bool {
    providers
        .values()
        .any(|provider| matches!(provider, HostProvider::Scene3D(_)))
}

/// The least time between two replacements of the glyph atlas for its own sake (a rebuild of a
/// full one) while a 3D repo scene is open. Each has every open scene loaded again: in the
/// background, but it is a walk and a layout of the repository each time, and a scene that
/// fills the atlas by itself would have it happen at every rebuild for nothing.
pub(super) const ATLAS_REBUILD_UNDER_SCENE_EVERY: std::time::Duration =
    std::time::Duration::from_secs(60);

/// How many turns of the loop in a row Stage asks for a frame on the glyph atlas's behalf
/// without one being drawn (every output hidden or covered) before it stops asking. A due
/// rebuild runs at the start of a drawn frame, so asking on when no output is drawing would wake
/// the loop at the display's rate for nothing until a window is shown again. A frame drawn for
/// any reason starts the asking again.
pub(super) const ATLAS_TICKS_WITHOUT_FRAME: u32 = 120;

/// What follows a replaced glyph atlas: the parts of [`StageApp`] that hold slot numbers of
/// their own, and where to say what went wrong. Borrowed apart from the app so the GPU context
/// can come from it or from a test.
struct AtlasFollowers<'a> {
    world_field: &'a mut super::world::WorldFieldHost,
    providers: &'a mut std::collections::HashMap<glyph_wm::SurfaceId, HostProvider>,
    diagnostics: &'a mut crate::metrics::StageDiagnostics,
    elapsed: f32,
}

/// Maximum consecutive bounded reconfigure + redraw retries after
/// `CurrentSurfaceTexture::{Lost, Outdated}` on a renderable output before giving up. Once
/// retries are exhausted, Stage enters `acquire_hold = Some(cause)` (clearing `needs_redraw`,
/// stopping commits from waking the output, and granting nothing) with `reconfigure_before_retry`
/// armed so the next recovery event tries once after reconfiguring the surface.
pub(super) const MAX_ACQUIRE_RECONFIGURE_RETRIES: u8 = 2;

/// Outcome of attempting to acquire the current swapchain texture for one output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AcquireOutcome {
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
pub(super) struct AcquireRecovery {
    pub(super) reconfigure: bool,
    pub(super) request_redraw: bool,
}

/// Preflight decision returned by [`begin_output_render`] when an output may proceed into
/// frame preparation and `get_current_texture()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OutputRenderPreflight {
    /// Whether `render_output` must reconfigure the swapchain surface *before* calling
    /// `get_current_texture()` (recovery retry after an acquire give-up on `Lost`, `Outdated`, or
    /// `Validation`, or a deferred swapchain config update such as `frame_latency` applied while
    /// non-renderable, unless `ScreenSet::resize` already reconfigured the surface).
    pub(super) reconfigure_before_acquire: bool,
}

/// Classify a `wgpu::Surface::get_current_texture()` result into either a drawable
/// `SurfaceTexture` or a typed [`AcquireOutcome`] for [`StageApp::finish_failed_acquire`].
pub(super) fn classify_surface_acquire(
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
pub(super) fn begin_output_render(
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
pub(super) fn handle_acquire_failure(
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
    pub(super) fn upload_provider_pixels(
        &mut self,
        override_gpu: Option<&glyph_gpu::gpu::GpuContext>,
    ) -> bool {
        let mut next_tex = self.next_texture_id;
        let mut uploaded = false;
        let mut child_synced_surfaces = Vec::new();
        let mut gpu_errors = Vec::new();
        {
            let (Some(gpu), Some(compositor)) =
                (override_gpu.or(self.gpu.as_ref()), self.compositor.as_mut())
            else {
                return false;
            };
            for (&sid, provider) in &mut self.providers {
                uploaded |= provider.upload_pixels_with_errors(gpu, compositor, &mut gpu_errors);
                if provider.sync_child_surfaces_with_errors(
                    gpu,
                    compositor,
                    &mut || {
                        let id = next_tex;
                        next_tex += 1;
                        id
                    },
                    &mut gpu_errors,
                ) {
                    uploaded = true;
                    child_synced_surfaces.push(sid);
                }
            }
        }
        for err in gpu_errors {
            self.diagnostics.record("warn", "dmabuf", err);
        }
        self.next_texture_id = next_tex;
        self.collect_retired_buffers();
        self.schedule_pending_gpu_releases();
        // Child surface uploads (Wayland popups/subsurfaces) do not always emit a toplevel
        // `SurfaceMessage::Commit`, so mark only the owning output if the window is shown.
        // Toplevel uploads flow through `poll_providers -> wm.commit_surface -> WmEffect::Damage`.
        for sid in child_synced_surfaces {
            self.mark_surface_output_if_shown(sid);
        }
        uploaded
    }

    /// Whether a full glyph atlas may be rebuilt at `now`: always with no repo scene open, and
    /// otherwise once [`ATLAS_REBUILD_UNDER_SCENE_EVERY`] has passed since the atlas was last
    /// replaced under one.
    fn atlas_rebuild_allowed(&self, now: Instant) -> bool {
        !repo_scene_open(&self.providers)
            || self.atlas_replaced_under_scene_at.is_none_or(|at| {
                now.saturating_duration_since(at) >= ATLAS_REBUILD_UNDER_SCENE_EVERY
            })
    }

    /// The settings [`Self::sync_text_render_config`] has to act on now, if it has anything to
    /// do: they changed, or a glyph atlas that ran out of room is due its rebuild.
    ///
    /// A full atlas is rebuilt by replacing it, exactly as a font weight change does, and the
    /// same things follow. One of them is loading every open repo scene again, which a scene
    /// does in the background ([`crate::providers::Scene3DProvider::reload_for_shared_atlas`]).
    /// With a scene open that is done at most once in [`ATLAS_REBUILD_UNDER_SCENE_EVERY`]; in
    /// between, the atlas stays full (what it held draws as ever, glyphs new to it wait), and
    /// the log says so once.
    fn text_render_sync_due(&mut self, now: Instant) -> Option<([u32; 3], bool)> {
        let want_bits = [
            self.live_config.compose.text_gamma.to_bits(),
            self.live_config.compose.text_softness.to_bits(),
            self.live_config.compose.font_weight as u32,
        ];
        let due = self
            .compositor
            .as_ref()
            .is_some_and(|c| c.atlas_rebuild_due_at(now));
        let held = due && !self.atlas_rebuild_allowed(now);
        if held && !self.atlas_rebuild_held {
            log::warn!(
                "glyph atlas: full; with a 3D repo scene open it is rebuilt at most once in \
                 {} s (each rebuild loads the scene again), and glyphs new to it draw nothing \
                 until then",
                ATLAS_REBUILD_UNDER_SCENE_EVERY.as_secs()
            );
        }
        self.atlas_rebuild_held = held;
        let family_changed =
            self.last_font_family.as_deref() != Some(self.live_config.compose.font_family.as_str());
        (self.last_text_render_cfg != Some(want_bits) || family_changed || (due && !held))
            .then_some((want_bits, family_changed))
    }

    /// Rebuilds a full glyph atlas at once, whatever is open, for a repo scene about to load:
    /// it resolves every glyph it shows while it loads, and a full atlas hands out none that
    /// are new, so the scene would come up blank. Returns whether the atlas was replaced.
    pub(super) fn rebuild_full_atlas_for_new_scene(
        &mut self,
        gpu_override: Option<&glyph_gpu::gpu::GpuContext>,
    ) -> bool {
        self.rebuild_full_atlas_for_new_scene_at(gpu_override, Instant::now())
    }

    pub(super) fn rebuild_full_atlas_for_new_scene_at(
        &mut self,
        gpu_override: Option<&glyph_gpu::gpu::GpuContext>,
        now: Instant,
    ) -> bool {
        let (Some(gpu), Some(compositor)) =
            (gpu_override.or(self.gpu.as_ref()), self.compositor.as_mut())
        else {
            return false;
        };
        if !compositor.rebuild_full_atlas_now_at(gpu, now) {
            return false;
        }
        Self::after_atlas_replaced(
            gpu,
            compositor,
            AtlasFollowers {
                world_field: &mut self.world_field,
                providers: &mut self.providers,
                diagnostics: &mut self.diagnostics,
                elapsed: self.start_time.elapsed().as_secs_f32(),
            },
        );
        // The scene about to open counts: if it fills the atlas itself, that is not rebuilt
        // again straight away.
        self.atlas_replaced_under_scene_at = Some(now);
        true
    }

    /// Whether frames should be kept coming for a glyph atlas rebuild that is due now
    /// ([`glyph_compose::StageCompositor::atlas_rebuild_pending`] and
    /// [`glyph_compose::StageCompositor::atlas_rebuild_due_at`]). Asked once each turn of the
    /// loop. Not while [`glyph_compose::ATLAS_REBUILD_MIN_INTERVAL`] or an open repo scene
    /// ([`ATLAS_REBUILD_UNDER_SCENE_EVERY`]) makes the rebuild wait
    /// ([`Self::atlas_rebuild_deadline`] wakes the loop via `ControlFlow::WaitUntil` when that
    /// cooldown ends without spinning at display refresh), and not once
    /// [`ATLAS_TICKS_WITHOUT_FRAME`] turns have asked without a frame being drawn.
    pub(super) fn atlas_rebuild_wants_frames(&mut self, now: Instant) -> bool {
        let Some(compositor) = self.compositor.as_ref() else {
            return false;
        };
        if !(compositor.atlas_rebuild_pending()
            && compositor.atlas_rebuild_due_at(now)
            && self.atlas_rebuild_allowed(now))
        {
            self.atlas_ticks_without_frame = 0;
            return false;
        }
        let syncs = compositor.glyph_syncs();
        if syncs == self.atlas_syncs_seen {
            self.atlas_ticks_without_frame = self.atlas_ticks_without_frame.saturating_add(1);
        } else {
            self.atlas_syncs_seen = syncs;
            self.atlas_ticks_without_frame = 0;
        }
        self.atlas_ticks_without_frame <= ATLAS_TICKS_WITHOUT_FRAME
    }

    /// When a pending rebuild ([`glyph_compose::StageCompositor::atlas_rebuild_pending`]) that is
    /// currently waiting on [`glyph_compose::ATLAS_REBUILD_MIN_INTERVAL`] or
    /// [`ATLAS_REBUILD_UNDER_SCENE_EVERY`] may go ahead, for the event loop to wake then via
    /// `ControlFlow::WaitUntil`: nothing else would draw a frame on a still screen. `None` when
    /// no rebuild is pending or when both cooldowns have elapsed (so it is due and allowed now).
    pub(super) fn atlas_rebuild_deadline(&self, now: Instant) -> Option<Instant> {
        let compositor = self.compositor.as_ref()?;
        if !compositor.atlas_rebuild_pending() {
            return None;
        }
        let comp_deadline = compositor.atlas_rebuild_deadline(now);
        let scene_deadline = (!self.atlas_rebuild_allowed(now))
            .then(|| {
                self.atlas_replaced_under_scene_at
                    .map(|at| at + ATLAS_REBUILD_UNDER_SCENE_EVERY)
            })
            .flatten();
        [comp_deadline, scene_deadline].into_iter().flatten().max()
    }

    /// Sync `live_config.compose` text rendering settings into `StageCompositor`, and rebuild
    /// its glyph atlas when that has run out of room ([`Self::text_render_sync_due`]).
    ///
    /// When the shared `FontAtlas` is replaced (a `font_weight` change, or a rebuild) via
    /// [`glyph_text::SharedGlyphAtlas::replace_font_atlas`] (which preserves the `"cousine"`
    /// sibling family for 3D scenes), invalidates `world_field` so `sync_live_world` rebuilds on
    /// this frame and reloads open `Scene3DProvider` (`+Repo`) windows against the fresh shared
    /// atlas so no 3D scene retains stale slot indices.
    pub(super) fn sync_text_render_config(&mut self) -> bool {
        self.sync_text_render_config_at(Instant::now())
    }

    pub(super) fn sync_text_render_config_at(&mut self, now: Instant) -> bool {
        let Some((want_bits, family_changed)) = self.text_render_sync_due(now) else {
            return false;
        };
        let rebuild = self.atlas_rebuild_allowed(now);
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return false;
        };
        let reloaded = Self::sync_text_render_config_inner(
            gpu,
            compositor,
            &self.live_config.compose,
            family_changed,
            rebuild,
            now,
            AtlasFollowers {
                world_field: &mut self.world_field,
                providers: &mut self.providers,
                diagnostics: &mut self.diagnostics,
                elapsed: self.start_time.elapsed().as_secs_f32(),
            },
        );
        self.note_text_render_sync(want_bits, reloaded, now)
    }

    /// What [`Self::sync_text_render_config`] keeps of a sync it has done: the settings it
    /// applied, and when the atlas was replaced under an open repo scene (the scene is being
    /// loaded again, and the next rebuild waits its minute). Returns `reloaded`.
    fn note_text_render_sync(&mut self, want_bits: [u32; 3], reloaded: bool, now: Instant) -> bool {
        self.last_text_render_cfg = Some(want_bits);
        self.last_font_family = Some(self.live_config.compose.font_family.clone());
        if reloaded && repo_scene_open(&self.providers) {
            self.atlas_replaced_under_scene_at = Some(now);
        }
        reloaded
    }

    #[cfg(test)]
    pub(super) fn sync_text_render_config_with_gpu(
        &mut self,
        gpu: &glyph_gpu::gpu::GpuContext,
    ) -> bool {
        self.sync_text_render_config_with_gpu_at(gpu, Instant::now())
    }

    #[cfg(test)]
    pub(super) fn sync_text_render_config_with_gpu_at(
        &mut self,
        gpu: &glyph_gpu::gpu::GpuContext,
        now: Instant,
    ) -> bool {
        let Some((want_bits, family_changed)) = self.text_render_sync_due(now) else {
            return false;
        };
        let rebuild = self.atlas_rebuild_allowed(now);
        let Some(compositor) = self.compositor.as_mut() else {
            return false;
        };
        let reloaded = Self::sync_text_render_config_inner(
            gpu,
            compositor,
            &self.live_config.compose,
            family_changed,
            rebuild,
            now,
            AtlasFollowers {
                world_field: &mut self.world_field,
                providers: &mut self.providers,
                diagnostics: &mut self.diagnostics,
                elapsed: self.start_time.elapsed().as_secs_f32(),
            },
        );
        self.note_text_render_sync(want_bits, reloaded, now)
    }

    fn sync_text_render_config_inner(
        gpu: &glyph_gpu::gpu::GpuContext,
        compositor: &mut glyph_compose::StageCompositor,
        compose_cfg: &crate::live_config::ComposeConfig,
        apply_family: bool,
        rebuild_full_atlas: bool,
        now: Instant,
        followers: AtlasFollowers<'_>,
    ) -> bool {
        let cfg = glyph_compose::batch::TextRenderConfig {
            gamma: compose_cfg.text_gamma,
            softness: compose_cfg.text_softness,
            font_weight: compose_cfg.font_weight,
        };
        let gen_before = compositor
            .shared_atlas()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation();
        let wanted_family = compose_cfg.font_family.trim().to_ascii_lowercase();
        let family_changed =
            apply_family && !wanted_family.is_empty() && compositor.set_font_family(&wanted_family);
        compositor.set_text_render_config(gpu, cfg);
        // A full atlas that is due its rebuild gets it here, where what follows a replaced
        // atlas follows it (`text_render_sync_due` has when it must wait).
        if rebuild_full_atlas {
            compositor.rebuild_full_atlas_at(gpu, now);
        }
        let gen_after = compositor
            .shared_atlas()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation();
        if gen_after == gen_before {
            if family_changed {
                if let Some(fresh_aspect) = compositor.font().map(|f| f.aspect) {
                    for provider in followers.providers.values_mut() {
                        if let HostProvider::Terminal(term) = provider {
                            term.set_font_aspect(fresh_aspect);
                        }
                    }
                }
            }
            return false;
        }
        Self::after_atlas_replaced(gpu, compositor, followers);
        true
    }

    /// What follows the shared glyph atlas being replaced (a font weight change, or a rebuild
    /// of a full one): every slot number handed out before is void, so the world field is
    /// built again on this frame and each open repo scene is loaded again against the fresh
    /// atlas, in the background.
    fn after_atlas_replaced(
        gpu: &glyph_gpu::gpu::GpuContext,
        compositor: &mut glyph_compose::StageCompositor,
        followers: AtlasFollowers<'_>,
    ) {
        let AtlasFollowers {
            world_field,
            providers,
            diagnostics,
            elapsed,
        } = followers;
        world_field.invalidate_for_atlas_reload();
        let fresh_aspect = compositor.font().map(|f| f.aspect);
        let mut reload_errors = Vec::new();
        for provider in providers.values_mut() {
            match provider {
                HostProvider::Scene3D(scene3d) => {
                    match scene3d.reload_for_shared_atlas(gpu, compositor) {
                        Ok(()) => {
                            let _ = scene3d.render_if_needed(gpu, compositor, elapsed);
                        }
                        Err(err) => {
                            reload_errors.push(format!(
                                "3D repo '{}' reload after the glyph atlas was replaced failed: {err}",
                                scene3d.repo_dir().display()
                            ));
                        }
                    }
                }
                HostProvider::Terminal(term) => {
                    if let Some(aspect) = fresh_aspect {
                        term.set_font_aspect(aspect);
                    }
                }
                _ => {}
            }
        }
        for err in reload_errors {
            diagnostics.record("warn", "repo", err);
        }
    }

    pub(super) fn render_offscreen_providers(&mut self, now: Instant) -> bool {
        // Avoid accumulating unresolved `GpuProfiler` timestamp queries when every output is
        // minimized (`0x0`) or occluded and `render_output` skips presenting (`end_frame()`).
        if !self.screens.any_renderable_output() {
            return false;
        }
        let atlas_reloaded = self.sync_text_render_config_at(now);
        if atlas_reloaded {
            self.screens.mark_redraw_all();
        }
        let elapsed = self.start_time.elapsed().as_secs_f32();
        let mut candidate_surfaces = Vec::new();
        for &sid in self.providers.keys() {
            if let Some(out_id) = self.shown_output_of_surface(sid) {
                if self.screens.is_output_renderable(out_id) {
                    candidate_surfaces.push((sid, out_id));
                }
            }
        }
        let mut rendered_outputs = Vec::new();
        if let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) {
            for (sid, out_id) in candidate_surfaces {
                if let Some(provider) = self.providers.get_mut(&sid) {
                    if provider.render_offscreen(gpu, compositor, elapsed)
                        && !rendered_outputs.contains(&out_id)
                    {
                        rendered_outputs.push(out_id);
                    }
                }
            }
        }
        let rendered_any = !rendered_outputs.is_empty();
        for out_id in rendered_outputs {
            self.screens.mark_redraw(out_id);
        }
        atlas_reloaded || rendered_any
    }

    pub(super) fn capture_output_png(
        &mut self,
        output_id: Option<OutputId>,
        path_str: &str,
    ) -> Result<serde_json::Value, String> {
        self.capture_output_png_inner(None, output_id, path_str)
    }

    #[cfg(test)]
    pub(super) fn capture_output_png_with_gpu(
        &mut self,
        gpu: &glyph_gpu::gpu::GpuContext,
        output_id: Option<OutputId>,
        path_str: &str,
    ) -> Result<serde_json::Value, String> {
        self.capture_output_png_inner(Some(gpu), output_id, path_str)
    }

    fn capture_output_png_inner(
        &mut self,
        gpu_override: Option<&glyph_gpu::gpu::GpuContext>,
        output_id: Option<OutputId>,
        path_str: &str,
    ) -> Result<serde_json::Value, String> {
        let target_out = output_id
            .or(self.wm.seat.active_output)
            .or_else(|| self.screens.output_ids().first().copied())
            .ok_or_else(|| "no active output available for capture".to_owned())?;
        // Validate output and GPU readiness BEFORE creating any parent directories on disk.
        let (width, height, scale_factor, camera) = {
            let Some(out) = self.wm.outputs.get(&target_out) else {
                return Err(format!("unknown output {}", target_out.0));
            };
            if let Some(scr) = self.screens.get(target_out) {
                let (pw, ph) = scr.physical_size();
                (pw.max(1), ph.max(1), scr.scale_factor.max(0.5), scr.camera)
            } else {
                let sf = out.scale_factor.max(0.5);
                (
                    (out.logical_size.0 * sf).round().max(1.0) as u32,
                    (out.logical_size.1 * sf).round().max(1.0) as u32,
                    sf,
                    default_camera_for_viewport(out.logical_size),
                )
            }
        };
        if gpu_override.or(self.gpu.as_ref()).is_none() || self.compositor.is_none() {
            return Err("GPU compositor not initialized".to_owned());
        }

        let path = PathBuf::from(path_str);
        verify_capture_target_path(&path)?;

        #[cfg(test)]
        if let Some(gpu) = gpu_override {
            self.sync_text_render_config_with_gpu(gpu);
        } else {
            self.sync_text_render_config();
        }
        #[cfg(not(test))]
        self.sync_text_render_config();

        let (prepared, world_active, built_huds) = self.run_presentation_forward_pass(target_out);
        let elapsed = self.start_time.elapsed().as_secs_f32();
        let drag_hint = self.drag.drag_hint_for_output(target_out, &self.wm);
        let clear_color = self.live_config.compose.clear_color;

        let window_draws = Self::build_window_draws(&prepared, self.live_config.theme.bg_panel.0);
        let hud_draws: Vec<HudLayerDraw<'_>> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudLayerDraw {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl.as_ref(),
            })
            .collect();
        let compose_frame = ComposeFrame {
            output_id: target_out,
            camera,
            clear_color,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint,
            glyph_mode: None,
        };
        let (Some(gpu), Some(compositor)) =
            (gpu_override.or(self.gpu.as_ref()), self.compositor.as_mut())
        else {
            return Err("GPU compositor not initialized".to_owned());
        };
        let world_field = &mut self.world_field;
        let rgba = compositor.try_render_to_rgba_scaled_with_bg(
            gpu,
            width,
            height,
            scale_factor,
            &compose_frame,
            |tex, cv, dv, fmt, w, h| {
                world_active && world_field.render_into(gpu, tex, cv, dv, fmt, w, h, elapsed)
            },
        )?;
        let bytes = write_png_atomic(&path, width, height, rgba)?;
        // Clear pending latency stamps for the terminals drawn in this capture without recording
        // PNG-encode time into swapchain queue-present latency rings.
        self.record_presented_terminal_latencies(&prepared, Instant::now(), false);
        Ok(serde_json::json!({
            "output_id": target_out.0,
            "path": path.display().to_string(),
            "width": width,
            "height": height,
            "scale_factor": scale_factor,
            "bytes": bytes,
        }))
    }

    /// Whether any active/renderable resident program will run in Phase 3 (`arrange`, `world`,
    /// or `hud`). When `false`, Phase 3 skips building `HostSnapshot` completely (true 0-cost
    /// suspension) while still executing O(1) automatic teardown paths.
    pub(super) fn has_live_render_work(&self) -> bool {
        cfg!(relax)
            && (self.live.has_active_hook(HookKind::Arrange)
                || self.live.has_active_hook(HookKind::World)
                || self.live.has_renderable_hud())
    }

    /// Phase 3: Ordered Presentation Forward Pass (`arrange` -> `world` -> `hud`) with
    /// automatic teardown whenever a resident program is disabled, hook-muted, unloaded, or
    /// faulted. Re-snapshots once before Phase 3 so every render hook observes consistent
    /// post-effect truth at 0-frame latency.
    pub(super) fn run_presentation_forward_pass(
        &mut self,
        output_id: OutputId,
    ) -> (Vec<PreparedWindow>, bool, Vec<BuiltHudLayer>) {
        let mut prepared = self.prepare_base_windows(output_id);
        let has_render_live = self.has_live_render_work();
        let frame_snap = if has_render_live {
            let arrange_dt = if self.live.has_active_hook(HookKind::Arrange) {
                let now = Instant::now();
                self.live_last_arrange
                    .replace(now)
                    .map_or(0.0, |prev| prev.elapsed().as_secs_f32().clamp(0.0, 0.1))
            } else {
                self.live_last_arrange = None;
                0.0
            };
            Some(self.build_live_snapshot_for_frame(output_id, arrange_dt, &prepared))
        } else {
            self.live_last_arrange = None;
            None
        };

        // Phase 3a: Arrange (exclusive owner; automatic teardown to WmState poses when inactive).
        self.apply_live_window_poses(
            output_id,
            &mut prepared,
            frame_snap.as_ref().map(Arc::clone),
        );

        // Phase 3b: World (exclusive owner; automatic teardown via world_field.clear_active()).
        let world_active = self.sync_live_world(output_id, frame_snap.as_ref().map(Arc::clone));

        // Phase 3c: Hud (additive in deterministic name order; sees updated world_stats).
        let hud_snap = match (frame_snap, world_active) {
            (Some(snap), true) if self.live.has_renderable_hud() => {
                let mut updated = (*snap).clone();
                updated.world_stats = self.world_field.stats_snapshot(
                    u32::try_from(self.live.loaded_count()).unwrap_or(u32::MAX),
                    self.live.guest_code_revision(),
                );
                Some(Arc::new(updated))
            }
            (snap, _) => snap,
        };
        let built_huds = self.build_hud_for_output(output_id, hud_snap);
        let _ = self.flush_live_fault_events();
        self.flush_plugin_runtime_events();
        (prepared, world_active, built_huds)
    }

    pub(super) fn prepare_base_windows(&mut self, output_id: OutputId) -> Vec<PreparedWindow> {
        let mut win_ids = Vec::new();
        {
            let Some(out) = self.wm.outputs.get(&output_id) else {
                return Vec::new();
            };
            let single = [out.active_workspace];
            let ws_slice: &[WorkspaceId] =
                if out.overview || self.wm.projection == CameraProjection::Perspective {
                    out.workspaces.as_slice()
                } else {
                    &single
                };
            for &ws_id in ws_slice {
                if let Some(ws) = self.wm.workspaces.get(&ws_id) {
                    ws.layout.for_each_window(&mut |wid| win_ids.push(wid));
                    win_ids.extend_from_slice(&ws.floating);
                }
            }
        }

        let now = Instant::now();
        let fleet_gen = self.fleet.generation();
        let config_gen = self.config_gen;
        let plugin_gen = self.ui_plugins.plugin_gen();
        let dock_cfg = self.dock.config();
        let dock_occludes_traffic_lights = cfg!(target_os = "macos")
            && (dock_cfg.collapsed || dock_cfg.side != glyph_ui::DockSide::Left);
        let flat_ortho_camera = self
            .wm
            .outputs
            .get(&output_id)
            .filter(|out| !out.overview && self.wm.projection == CameraProjection::Ortho)
            .and_then(|_| self.screens.get(output_id))
            .map(|s| (s.logical_size, s.camera.target, s.camera.zoom));
        let mut fleet_view: Option<crate::fleet_bridge::FleetView> = None;
        let mut prepared = Vec::with_capacity(win_ids.len());
        for win_id in win_ids {
            let Some(win) = self.wm.windows.get(&win_id) else {
                continue;
            };
            if !win.visible {
                continue;
            }
            let win_surface = win.surface;
            let win_focused = win.flags.focused;
            let win_urgent = win.flags.urgent;
            let anim = self.animator.visual_window(win);
            let win_fullscreen = win.flags.fullscreen;
            let width_bits = anim.bounds.width.to_bits();
            let leading_inset = if dock_occludes_traffic_lights {
                if let Some(((vw, vh), target, zoom)) = flat_ortho_camera {
                    // `anim.transform.translation` is the window's top-left corner in Stage world
                    // space (+X right, +Y up). Project via the output's ortho camera so workspace
                    // grid origins, output positions, RowSlide, and CameraPan all match.
                    let screen_x = vw * 0.5 + (anim.transform.translation.x - target.x) * zoom;
                    let screen_y = vh * 0.5 - (anim.transform.translation.y - target.y) * zoom;
                    let screen_w = anim.bounds.width * zoom;
                    if screen_y < 36.0
                        && screen_x < MACOS_TRAFFIC_LIGHT_INSET_PX
                        && screen_x + screen_w > 0.0
                    {
                        (MACOS_TRAFFIC_LIGHT_INSET_PX - screen_x)
                            .clamp(0.0, MACOS_TRAFFIC_LIGHT_INSET_PX)
                    } else {
                        0.0
                    }
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let leading_inset_bits = leading_inset.to_bits();
            let tab_ids = self.wm.tab_siblings(win_id);

            let cached_hit = self.titlebar_cache.get(&win_id).and_then(|cached| {
                let k = &cached.key;
                let tabs_match = k.tabs.len() == tab_ids.len()
                    && k.tabs
                        .iter()
                        .zip(&tab_ids)
                        .all(|((ctid, ctitle, cactive), &tid)| {
                            *ctid == tid.0
                                && *cactive == (tid == win_id)
                                && self
                                    .wm
                                    .windows
                                    .get(&tid)
                                    .is_some_and(|tw| tw.title == *ctitle)
                        });
                (k.surface_id == win_surface.0
                    && k.focused == win_focused
                    && k.urgent == win_urgent
                    && k.width_bits == width_bits
                    && k.leading_inset_bits == leading_inset_bits
                    && k.fleet_gen == fleet_gen
                    && k.config_gen == config_gen
                    && k.plugin_gen == plugin_gen
                    && k.title == win.title
                    && k.app_id == win.app_id
                    && tabs_match)
                    .then(|| Arc::clone(&cached.draw_list))
            });

            let title_bar = if let Some(dl) = cached_hit {
                dl
            } else {
                let tabs: Vec<(u64, String, bool)> = tab_ids
                    .into_iter()
                    .filter_map(|tid| {
                        let tw = self.wm.windows.get(&tid)?;
                        Some((tid.0, tw.title.clone(), tid == win_id))
                    })
                    .collect();
                let fv = fleet_view.get_or_insert_with(|| self.fleet.view());
                let status_badge = local_terminal_badge_with_view(
                    fv,
                    self.providers.get(&win_surface),
                    &win.title,
                );
                let title_model = TitleBarModel {
                    window_id: win_id.0,
                    title: win.title.clone(),
                    app_id: win.app_id.clone(),
                    focused: win_focused,
                    urgent: win_urgent,
                    tabs: tabs.clone(),
                    status_badge,
                    leading_inset,
                };
                let dl = Arc::new(self.ui_plugins.build_title_bar(
                    &title_model,
                    anim.bounds.width,
                    &self.live_config.theme,
                ));
                let key = TitleBarCacheKey {
                    surface_id: win_surface.0,
                    title: title_model.title,
                    app_id: title_model.app_id,
                    focused: win_focused,
                    urgent: win_urgent,
                    width_bits,
                    leading_inset_bits,
                    tabs,
                    fleet_gen,
                    config_gen,
                    plugin_gen,
                };
                self.titlebar_cache.insert(
                    win_id,
                    CachedTitleBar {
                        key,
                        draw_list: Arc::clone(&dl),
                    },
                );
                dl
            };
            if !self
                .window_titlebars
                .get(&win_id)
                .is_some_and(|prev| Arc::ptr_eq(prev, &title_bar))
            {
                self.window_titlebars.insert(win_id, Arc::clone(&title_bar));
            }
            let label = self
                .wm
                .windows
                .get(&win_id)
                .map_or_else(String::new, |w| w.title.clone());
            let (raw_screen, selection, texture, src_rect, overlays) =
                match self.providers.get(&win_surface) {
                    Some(slot) => {
                        let s = slot.as_provider().cell_screen().zip(slot.cell_size());
                        let sel = match slot {
                            HostProvider::Terminal(term) => {
                                let (sel_bg, sel_fg) = if self.live_config.terminal.override_colors
                                {
                                    (
                                        rgba_f32_to_u32(self.live_config.terminal.selection_bg),
                                        rgba_f32_to_u32(self.live_config.terminal.selection_fg),
                                    )
                                } else {
                                    (
                                        rgba_f32_to_u32(self.live_config.theme.bg_selected.0),
                                        rgba_f32_to_u32(self.live_config.theme.text_primary.0),
                                    )
                                };
                                term.selection_bounds().map(|b| CellSelection {
                                    start_row: b.start_row,
                                    start_col: b.start_col,
                                    end_row: b.end_row,
                                    end_col: b.end_col,
                                    block: b.block,
                                    bg: sel_bg,
                                    fg: Some(sel_fg),
                                })
                            }
                            _ => None,
                        };
                        let t = slot.as_provider().external_texture();
                        let sr = slot.as_provider().texture_src_rect();
                        let o = slot.overlays();
                        (s, sel, t, sr, o)
                    }
                    None => (None, None, None, None, Vec::new()),
                };
            let screen = raw_screen.map(|(scr, cell_size)| {
                let hovered = self.screen_with_hovered_link(win_id, win_surface, &scr);
                let colored = apply_terminal_color_overrides(&hovered, &self.live_config.terminal);
                (colored, cell_size)
            });
            let kill_arm_progress = self
                .kill_arm
                .progress(&self.window_kill_target(win_id), now);
            prepared.push(PreparedWindow {
                id: win_id,
                transform: anim.transform,
                bounds: anim.bounds,
                clip: anim.clip,
                focused: win_focused,
                urgent: win_urgent,
                kill_arm_progress,
                fullscreen: win_fullscreen,
                opacity: anim.opacity,
                title_bar,
                screen,
                selection,
                texture,
                src_rect,
                overlays,
                label,
            });
        }
        prepared
    }

    /// Phase 3a: run the single active `arrange` owner over prepared windows and recompute
    /// oriented clip boxes. When no active `arrange` owner exists, windows keep their exact
    /// baseline `WmState` poses (automatic teardown).
    fn apply_live_window_poses(
        &mut self,
        output_id: OutputId,
        prepared: &mut [PreparedWindow],
        frame_snapshot: Option<Arc<HostSnapshot>>,
    ) {
        if !cfg!(relax) || prepared.is_empty() || !self.live.has_active_hook(HookKind::Arrange) {
            if self.active_overlay_output() == Some(output_id)
                || self.wm.windows.is_empty()
                || !self.live.has_active_hook(HookKind::Arrange)
            {
                self.live_pose_wants_tick = false;
                self.live_last_arrange = None;
            }
            return;
        }
        let Some(frame_snapshot) = frame_snapshot else {
            return;
        };
        let pass = self.live.run_arrange(frame_snapshot);
        self.push_deferred_live_effects(pass.deferred_effects);
        self.live_pose_wants_tick = pass.wants_tick;
        for (pw, ov) in prepared.iter_mut().zip(pass.overrides) {
            if let Some(ov) = ov {
                apply_live_pose_override(pw, ov);
            }
        }
    }

    /// Whether `layer_id` belongs to a host-owned WM HUD layer (dock/minimap/palette) eligible
    /// for `parse_hud_hit_action`. Excludes modal overlays, `perf_hud_layer`, `UiTemplate`s, and
    /// sandboxed live guest HUD layers (`LIVE_HUD_LAYER_BASE`) so guest hit IDs like `close:7`
    /// can never bypass `LiveEffect`'s allowlist.
    pub(super) fn is_wm_hud_hit_layer(&self, layer_id: glyph_wm::LayerSurfaceId) -> bool {
        layer_id != self.perf_hud_layer
            && layer_id != self.empty_viewport_layer
            && layer_id != self.settings_layer
            && layer_id != self.guide_layer
            && layer_id != self.viewer_layer
            && layer_id != self.spawn_modal_layer
            && !Self::is_live_hud_layer(layer_id)
            && !self.templates.values().any(|(lid, _)| *lid == layer_id)
    }

    pub(super) fn build_window_draws(
        prepared: &[PreparedWindow],
        placeholder_color: [f32; 4],
    ) -> Vec<WindowDraw<'_>> {
        prepared
            .iter()
            .map(|pw| {
                let content = if let Some((screen, cell_size)) = &pw.screen {
                    WindowContent::Terminal {
                        screen: screen.as_ref(),
                        cell_size: *cell_size,
                        cursor_visible: screen.cursor.visible && pw.focused,
                        selection: pw.selection,
                    }
                } else if let Some(tex) = pw.texture {
                    WindowContent::Texture {
                        texture_id: tex.texture_id,
                        size_px: (tex.width, tex.height),
                        expect_px: tex.expect_px,
                        premultiplied: tex.premultiplied,
                        src_rect: pw.src_rect,
                    }
                } else {
                    WindowContent::Placeholder {
                        color: placeholder_color,
                        label: &pw.label,
                    }
                };
                WindowDraw {
                    id: pw.id,
                    transform: pw.transform,
                    bounds: pw.bounds,
                    clip: pw.clip,
                    focused: pw.focused,
                    urgent: pw.urgent,
                    kill_arm_progress: pw.kill_arm_progress,
                    opacity: pw.opacity,
                    title_bar: (!pw.fullscreen).then_some(pw.title_bar.as_ref()),
                    content,
                    overlays: &pw.overlays,
                    glyph_mode: None,
                }
            })
            .collect()
    }

    /// Preflight gate at the top of [`Self::render_output`]: refreshes `inner_size` from the OS
    /// window when present, returns `None` (and clears `needs_redraw`) when occluded or `0x0`,
    /// and returns `Some(preflight)` when the output may proceed to snapshot +
    /// `get_current_texture()` (including a single OS-redraw retry from `acquire_hold`).
    pub(super) fn render_output_preflight(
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
    fn apply_pre_acquire_reconfigure(&mut self, output_id: OutputId, reconfigure: bool) {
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
    pub(super) fn finish_failed_acquire(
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

    /// Shared preflight + render-time animation step + presentation forward pass prelude executed
    /// by `render_output` and headless present / acquire-failure test entry points.
    fn prepare_output_frame(
        &mut self,
        output_id: OutputId,
        render_now: Instant,
    ) -> Option<PreparedOutputFrame> {
        let preflight = self.render_output_preflight(output_id)?;
        // Step animated poses right before drawing `output_id` (real VSync-to-VSync `dt`, never
        // `AboutToWait` `dt ≈ 1 ms` right after the previous present).
        self.step_animations_for_output(output_id, render_now);
        let hud_t0 = Instant::now();
        self.sync_text_render_config();
        let (prepared, world_active, built_huds) = self.run_presentation_forward_pass(output_id);
        let elapsed = self.start_time.elapsed().as_secs_f32();
        // Exclude modal overlays, `perf_hud_layer`, live `UiTemplate` layers, and sandboxed live
        // guest HUD cards (`LIVE_HUD_LAYER_BASE`) from WM `hit_regions` so clicks on guest cards
        // can never reach `parse_hud_hit_action` (e.g. a guest emitting `close:7`).
        let hit_regions: Vec<HudHitRegion> = built_huds
            .iter()
            .filter(|(layer_id, _, _)| self.is_wm_hud_hit_layer(*layer_id))
            .map(|(layer_id, rect, dl)| HudHitRegion {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: Arc::clone(dl),
            })
            .collect();
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.hit_regions = hit_regions;
        }
        let hud_build_ms = hud_t0.elapsed().as_secs_f64() * 1000.0;
        Some(PreparedOutputFrame {
            prepared,
            world_active,
            built_huds,
            elapsed,
            hud_build_ms,
            reconfigure_before_acquire: preflight.reconfigure_before_acquire,
        })
    }

    pub(super) fn render_output(&mut self, output_id: OutputId) {
        let render_now = Instant::now();
        let Some(PreparedOutputFrame {
            prepared,
            world_active,
            built_huds,
            elapsed,
            hud_build_ms,
            reconfigure_before_acquire,
        }) = self.prepare_output_frame(output_id, render_now)
        else {
            return;
        };

        if self.gpu.is_none() || self.compositor.is_none() {
            self.screens.clear_redraw(output_id);
            return;
        }

        self.apply_pre_acquire_reconfigure(output_id, reconfigure_before_acquire);

        let acquire_t0 = Instant::now();
        let acquired = {
            let Some(screen) = self.screens.get_mut(output_id) else {
                self.screens.clear_redraw(output_id);
                return;
            };
            screen.surface.get_current_texture()
        };
        let frame_tex = match classify_surface_acquire(acquired) {
            Ok(tex) => tex,
            Err(outcome) => {
                self.finish_failed_acquire(output_id, outcome);
                return;
            }
        };
        let acquire_end = Instant::now();
        let acquire_duration = acquire_end.saturating_duration_since(acquire_t0);
        let acquire_ms = acquire_duration.as_secs_f64() * 1000.0;
        self.screens
            .note_output_acquire_completed(output_id, acquire_end, acquire_duration);

        let window_draws = Self::build_window_draws(&prepared, self.live_config.theme.bg_panel.0);
        let hud_draws: Vec<HudLayerDraw<'_>> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudLayerDraw {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl.as_ref(),
            })
            .collect();

        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            self.screens.clear_redraw(output_id);
            return;
        };
        let Some(screen) = self.screens.get_mut(output_id) else {
            self.screens.clear_redraw(output_id);
            return;
        };

        let compose_t0 = Instant::now();
        let color_view = frame_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let (width, height) = screen.physical_size();
        let target = StageTarget {
            color_view: &color_view,
            depth_view: &screen.depth_view,
            color_format: screen.config.format,
            width,
            height,
            scale_factor: screen.scale_factor,
        };
        let drag_hint = self.drag.drag_hint_for_output(output_id, &self.wm);
        let compose_frame = ComposeFrame {
            output_id,
            camera: screen.camera,
            clear_color: self.live_config.compose.clear_color,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint,
            glyph_mode: None,
        };

        let world_drawn = world_active
            && self.world_field.render_into(
                gpu,
                &frame_tex.texture,
                &color_view,
                &screen.depth_view,
                screen.config.format,
                width,
                height,
                elapsed,
            );
        if world_drawn {
            compositor.render_over_background(gpu, target, &compose_frame);
        } else {
            compositor.render(gpu, target, &compose_frame);
        }
        let compose_ms = compose_t0.elapsed().as_secs_f64() * 1000.0;
        let dump = compositor.inspect_last_plan();

        let present_t0 = Instant::now();
        screen.window.pre_present_notify();
        gpu.queue.present(frame_tex);
        let present_ms = present_t0.elapsed().as_secs_f64() * 1000.0;
        self.finish_presented_output(
            output_id,
            Instant::now(),
            &prepared,
            dump,
            hud_build_ms,
            acquire_ms,
            compose_ms,
            present_ms,
        );
    }

    /// Record terminal `key_to_present` / `cells_to_present` queue-present latencies into
    /// [`StageMetrics`] for every terminal drawn in `prepared` (when `record_latencies` is `true`,
    /// i.e. a swapchain present rather than a PNG capture), or clear pending latency stamps when
    /// `record_latencies` is `false`.
    pub(super) fn record_presented_terminal_latencies(
        &mut self,
        prepared: &[PreparedWindow],
        presented_at: Instant,
        record_latencies: bool,
    ) {
        for pw in prepared {
            let Some(sid) = self.wm.windows.get(&pw.id).map(|w| w.surface) else {
                continue;
            };
            if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) {
                if record_latencies {
                    let (key_ms, cells_ms) = term.take_presented_latencies(presented_at);
                    if let Some(ms) = key_ms {
                        self.metrics.record_key_to_present_ms(ms);
                    }
                    if let Some(ms) = cells_ms {
                        self.metrics.record_cells_to_present_ms(ms);
                    }
                } else {
                    term.clear_pending_latencies();
                }
            }
        }
    }

    /// Complete post-present bookkeeping for `output_id` after `gpu.queue.present(frame_tex)`:
    /// runs [`OutputSyncState::on_presented`] (Wayland animation re-arm, DisplayLink `last_present_t`
    /// / unpause, or TimerPaced animation slot defer), resets bounded acquire-timeout retries,
    /// reconciles terminal visibility, records queue-present latencies for `prepared`, flushes
    /// GPU releases, records frame metrics/probes, and completes Wayland frame callbacks for
    /// `prepared`.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal post-present bookkeeping taking the phase timings collected in render_output"
    )]
    pub(super) fn finish_presented_output(
        &mut self,
        output_id: OutputId,
        presented_at: Instant,
        prepared: &[PreparedWindow],
        dump: Option<glyph_compose::SceneDump>,
        hud_build_ms: f64,
        acquire_ms: f64,
        compose_ms: f64,
        present_ms: f64,
    ) {
        let still_animating = self.output_has_pending_animation(output_id, presented_at);
        if !still_animating {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
        }
        if !self.dock.is_scroll_animating() {
            self.last_global_anim_step = None;
        }
        self.screens
            .note_output_presented_at(output_id, presented_at, still_animating);
        self.sync_provider_output_state();
        self.record_presented_terminal_latencies(prepared, presented_at, true);
        self.clear_pending_latencies_for_hidden_on_output(output_id);

        let rel_t0 = Instant::now();
        self.flush_completed_gpu_releases();
        let gpu_release_ms = rel_t0.elapsed().as_secs_f64() * 1000.0;

        let frame_now = presented_at;
        let (prev_frame_at, was_continuous) = match self.outputs.get_mut(&output_id) {
            Some(out) => {
                if dump.is_some() {
                    out.scene_dump = dump;
                }
                let was = (out.last_frame_at, out.continuous_frame);
                out.last_frame_at = Some(frame_now);
                out.continuous_frame = still_animating;
                was
            }
            None => (None, false),
        };
        let dt_ms = prev_frame_at.map_or(0.0, |prev| {
            frame_now.saturating_duration_since(prev).as_secs_f64() * 1000.0
        });
        let refresh_ms = self
            .screens
            .output_refresh_interval(output_id)
            .as_secs_f64()
            * 1000.0;
        let phases = FramePhases {
            tick_ms: std::mem::take(&mut self.last_tick_phase_ms),
            providers_ms: std::mem::take(&mut self.last_providers_phase_ms),
            hud_build_ms,
            acquire_ms,
            compose_ms,
            present_ms,
            gpu_release_ms,
            dt_ms,
            after_idle: !was_continuous,
            refresh_ms,
        };
        self.metrics
            .record_output_frame_phases(output_id, frame_now, phases);
        let active_transition = self.evaluate_probes();
        if consume_probe_redraw_gate(output_id, active_transition, &mut self.outputs) {
            self.screens.mark_redraw_all();
        }

        // Pace nested Wayland clients at display refresh: complete their frame callbacks
        // and flush immediately so 60/120fps clients never stall a full turn.
        if self.wayland.is_active() {
            let now_ms = self.wayland.now_ms();
            let drawn: Vec<WindowId> = prepared.iter().map(|pw| pw.id).collect();
            for win_id in drawn {
                let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
                    continue;
                };
                if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                    w.frame_done(now_ms);
                    for cmd in w.take_commands() {
                        self.wayland.send(cmd);
                    }
                }
            }
        }
    }

    /// Headless test entry point executing the exact production preflight, render-time animation
    /// step, forward pass, pre-acquire recovery reconfigure, acquire-slot anchoring, and
    /// post-present grant/bookkeeping path for `output_id` without a live OS swapchain.
    #[cfg(test)]
    pub(super) fn present_output_for_test(&mut self, output_id: OutputId) -> Option<Vec<WindowId>> {
        self.present_output_at_for_test(output_id, Instant::now())
    }

    /// Like [`Self::present_output_for_test`], anchoring `next_slot` and render-time animation
    /// stepping at an explicit `acquire_end` instant for deterministic zero-sleep tests.
    #[cfg(test)]
    pub(super) fn present_output_at_for_test(
        &mut self,
        output_id: OutputId,
        acquire_end: Instant,
    ) -> Option<Vec<WindowId>> {
        self.present_output_with_acquire_for_test(output_id, acquire_end, std::time::Duration::ZERO)
    }

    /// Like [`Self::present_output_at_for_test`], with an explicit `acquire_duration` to test
    /// `TimerPaced`'s `acquire_ms > 0.25 * refresh` VSync phase-snap threshold deterministically.
    #[cfg(test)]
    pub(super) fn present_output_with_acquire_for_test(
        &mut self,
        output_id: OutputId,
        acquire_end: Instant,
        acquire_duration: std::time::Duration,
    ) -> Option<Vec<WindowId>> {
        let frame = self.prepare_output_frame(output_id, acquire_end)?;
        self.apply_pre_acquire_reconfigure(output_id, frame.reconfigure_before_acquire);
        self.screens
            .note_output_acquire_completed(output_id, acquire_end, acquire_duration);
        let drawn: Vec<WindowId> = frame.prepared.iter().map(|pw| pw.id).collect();
        self.finish_presented_output(
            output_id,
            acquire_end,
            &frame.prepared,
            None,
            frame.hud_build_ms,
            acquire_duration.as_secs_f64() * 1000.0,
            0.0,
            0.0,
        );
        Some(drawn)
    }

    /// Headless test entry point executing the exact production `render_output` preflight,
    /// presentation forward pass, pre-acquire recovery reconfigure, `wgpu::CurrentSurfaceTexture`
    /// classification, and `finish_failed_acquire` path without a live OS swapchain.
    #[cfg(test)]
    pub(super) fn render_output_acquire_failure_for_test(
        &mut self,
        output_id: OutputId,
        acquired: wgpu::CurrentSurfaceTexture,
    ) -> Option<AcquireRecovery> {
        let frame = self.prepare_output_frame(output_id, Instant::now())?;
        self.apply_pre_acquire_reconfigure(output_id, frame.reconfigure_before_acquire);
        let outcome = classify_surface_acquire(acquired)
            .expect_err("render_output_acquire_failure_for_test expects a failed acquire outcome");
        Some(self.finish_failed_acquire(output_id, outcome))
    }

    /// Headless test entry point simulating an output becoming `0x0` or occluded *between*
    /// preflight and `finish_failed_acquire` (e.g. minimized during a 1 s acquire timeout).
    #[cfg(test)]
    pub(super) fn render_output_acquire_failure_with_mid_transition_for_test(
        &mut self,
        output_id: OutputId,
        acquired: wgpu::CurrentSurfaceTexture,
        mid_acquire: impl FnOnce(&mut Self),
    ) -> Option<AcquireRecovery> {
        let frame = self.prepare_output_frame(output_id, Instant::now())?;
        self.apply_pre_acquire_reconfigure(output_id, frame.reconfigure_before_acquire);
        mid_acquire(self);
        let outcome = classify_surface_acquire(acquired).expect_err(
            "render_output_acquire_failure_with_mid_transition_for_test expects a failed acquire outcome",
        );
        Some(self.finish_failed_acquire(output_id, outcome))
    }
}

/// Apply a guest [`PoseOverride`] onto a prepared window slab and recompute its oriented
/// [`ClipBox`] so angled 3D slabs never clip against their pre-override flat bounds.
fn apply_live_pose_override(pw: &mut PreparedWindow, ov: PoseOverride) {
    let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
    pw.transform.translation = glam::Vec3::new(
        finite(ov.translation[0], pw.transform.translation.x).clamp(-100_000.0, 100_000.0),
        finite(ov.translation[1], pw.transform.translation.y).clamp(-100_000.0, 100_000.0),
        finite(ov.translation[2], pw.transform.translation.z).clamp(-100_000.0, 100_000.0),
    );
    let yaw = finite(ov.euler_ypr[0], 0.0);
    let pitch = finite(ov.euler_ypr[1], 0.0);
    let roll = finite(ov.euler_ypr[2], 0.0);
    pw.transform.rotation = glam::Quat::from_euler(glam::EulerRot::YXZ, yaw, pitch, roll);
    pw.transform.scale = finite(ov.scale, pw.transform.scale).clamp(0.05, 8.0);
    pw.opacity = finite(ov.opacity, pw.opacity).clamp(0.0, 1.0);
    pw.clip = Some(ClipBox::from_slab(pw.transform, pw.bounds));
}

/// Apply optional Stage terminal color overrides to a [`Screen`], remapping only cells whose
/// foreground/background match the daemon's defaults so explicit ANSI/truecolor highlights stay
/// untouched. Returns a cloned `Arc` with zero allocation when `cfg.override_colors` is `false`.
pub(super) fn apply_terminal_color_overrides(
    screen: &Arc<Screen>,
    cfg: &crate::live_config::TerminalConfig,
) -> Arc<Screen> {
    if !cfg.override_colors {
        return Arc::clone(screen);
    }
    let old_bg_rgb = screen.default_bg & 0x00FF_FFFF;
    let old_fg_rgb = screen.default_fg & 0x00FF_FFFF;
    let new_bg = rgba_f32_to_u32(cfg.bg_color) | 0xFF00_0000;
    let new_fg = rgba_f32_to_u32(cfg.fg_color) | 0xFF00_0000;
    let new_cursor = rgba_f32_to_u32(cfg.cursor_color);

    let mut cloned = (**screen).clone();
    cloned.default_bg = new_bg;
    cloned.default_fg = new_fg;
    cloned.cursor_color = new_cursor;
    for cell in &mut cloned.cells {
        let inverse = (cell.attrs & term_cells::attrs::INVERSE) != 0;
        let bg_match = if inverse { old_fg_rgb } else { old_bg_rgb };
        let bg_repl = if inverse { new_fg } else { new_bg };
        let fg_match = if inverse { old_bg_rgb } else { old_fg_rgb };
        let fg_repl = if inverse { new_bg } else { new_fg };
        if (cell.bg & 0x00FF_FFFF) == bg_match && (cell.bg >> 24) != 0 {
            cell.bg = bg_repl;
        }
        if (cell.fg & 0x00FF_FFFF) == fg_match && (cell.fg >> 24) != 0 {
            cell.fg = fg_repl;
        }
    }
    // Fold override values deterministically into `generation` AND every `row_gen` entry so
    // unchanged frames preserve incremental updates while live Color Picker drags (including
    // fg-only edits) force a full row rebuild immediately.
    let tag = ((u64::from(new_bg) << 32)
        ^ u64::from(new_fg)
        ^ u64::from(new_cursor).rotate_left(17)
        ^ 0x9E37_79B9_7F4A_7C15)
        .max(1);
    cloned.generation = cloned.generation.wrapping_add(tag);
    for rg in &mut cloned.row_gen {
        *rg = rg.wrapping_add(tag);
    }
    Arc::new(cloned)
}

#[cfg(test)]
mod terminal_color_tests {
    use super::*;
    use term_cells::Cell;

    #[test]
    fn terminal_color_overrides_noop_when_disabled_and_preserve_explicit_colors() {
        let mut s = Screen::new(4, 1);
        s.default_bg = 0xFF10_141C;
        s.default_fg = 0xFFE0_E4EC;
        s.cursor_color = 0xFFFF_FFFF;
        s.cells[0] = Cell {
            fg: s.default_fg,
            bg: s.default_bg,
            ..Cell::default()
        };
        s.cells[1] = Cell {
            fg: 0xFFFF_5555,
            bg: 0xFF22_3344,
            ..Cell::default()
        };
        s.cells[2] = Cell {
            fg: s.default_bg,
            bg: s.default_fg,
            attrs: term_cells::attrs::INVERSE,
            ..Cell::default()
        };
        let orig_row_gen = s.row_gen[0];
        let arc = Arc::new(s);
        let mut cfg = crate::live_config::TerminalConfig::default();

        // Disabled: exact same Arc pointer, zero clone.
        let same = apply_terminal_color_overrides(&arc, &cfg);
        assert!(Arc::ptr_eq(&arc, &same));

        // Enabled: default and INVERSE cells follow override; explicit ANSI/truecolor stay intact.
        cfg.override_colors = true;
        cfg.bg_color = [0.2, 0.1, 0.3, 1.0];
        cfg.fg_color = [0.9, 0.8, 0.7, 1.0];
        cfg.cursor_color = [0.1, 0.9, 0.2, 1.0];
        let out = apply_terminal_color_overrides(&arc, &cfg);
        assert_eq!(out.default_bg, rgba_f32_to_u32(cfg.bg_color) | 0xFF00_0000);
        assert_eq!(out.default_fg, rgba_f32_to_u32(cfg.fg_color) | 0xFF00_0000);
        assert_eq!(out.cursor_color, rgba_f32_to_u32(cfg.cursor_color));
        assert_eq!(out.cells[0].bg, out.default_bg);
        assert_eq!(out.cells[0].fg, out.default_fg);
        assert_eq!(out.cells[1].fg, 0xFFFF_5555);
        assert_eq!(out.cells[1].bg, 0xFF22_3344);
        assert_eq!(out.cells[2].fg, out.default_bg);
        assert_eq!(out.cells[2].bg, out.default_fg);
        assert_ne!(out.generation, arc.generation);
        assert_ne!(out.row_gen[0], orig_row_gen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::ScratchDir;

    #[test]
    fn live_pose_override_updates_transform_opacity_and_oriented_clip_box() {
        let bounds = glyph_wm::Bounds3D::flat(800.0, 600.0);
        let initial = glyph_wm::Transform3D::from_translation(glam::Vec3::new(0.0, 600.0, 0.0));
        let mut pw = PreparedWindow {
            id: WindowId(7),
            transform: initial,
            bounds,
            clip: Some(ClipBox::from_slab(initial, bounds)),
            focused: true,
            urgent: false,
            kill_arm_progress: 0.0,
            fullscreen: false,
            opacity: 1.0,
            title_bar: Arc::new(UiDrawList::default()),
            screen: None,
            selection: None,
            texture: None,
            src_rect: None,
            overlays: Vec::new(),
            label: "term".to_owned(),
        };

        let yaw = 0.4_f32;
        apply_live_pose_override(
            &mut pw,
            PoseOverride {
                translation: [120.0, 580.0, 90.0],
                euler_ypr: [yaw, 0.05, 0.0],
                scale: 1.05,
                opacity: 0.85,
            },
        );
        assert_eq!(
            pw.transform.translation,
            glam::Vec3::new(120.0, 580.0, 90.0)
        );
        assert!((pw.transform.scale - 1.05).abs() < 1e-6);
        assert!((pw.opacity - 0.85).abs() < 1e-6);
        let center_world = pw
            .transform
            .transform_point(glam::Vec3::new(400.0, -300.0, 0.0));
        let clip = pw.clip.expect("recomputed clip box");
        assert!(
            clip.contains_world(center_world),
            "oriented clip box must contain the rotated slab center"
        );
        assert!(
            !clip.contains_world(glam::Vec3::new(5000.0, 5000.0, 0.0)),
            "oriented clip box must reject far-away points"
        );
    }

    #[test]
    fn live_hud_layers_are_excluded_from_wm_hit_regions() {
        let dir = ScratchDir::new("live-hit-exclude");
        let app = crate::app::control::tests::test_app(&dir.0);
        let live_layer = glyph_wm::LayerSurfaceId(StageApp::LIVE_HUD_LAYER_BASE | 1);
        let dock_layer = glyph_wm::LayerSurfaceId(1);
        assert!(
            !app.is_wm_hud_hit_layer(live_layer),
            "live guest HUD layers must be excluded from WM hit_regions so guest hit IDs like close:7 cannot reach parse_hud_hit_action"
        );
        assert!(app.is_wm_hud_hit_layer(dock_layer));
    }

    #[test]
    fn capture_guards_reject_symlinks_and_permissive_parents() {
        let dir = ScratchDir::new("guards");

        // Atomic PNG write creates valid 0o600 PNG with no leftover temp files.
        let png_path = dir.0.join("shots").join("out.png");
        let rgba = vec![
            255u8, 0, 128, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let written = write_png_atomic(&png_path, 2, 2, rgba.clone()).expect("write png");
        assert!(written > 8);
        let raw = std::fs::read(&png_path).expect("read png");
        assert_eq!(&raw[..8], b"\x89PNG\r\n\x1a\n");

        // Reject empty path and existing directory target.
        assert!(verify_capture_target_path(Path::new("")).is_err());
        assert!(verify_capture_target_path(&dir.0.join("shots")).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::symlink_metadata(&png_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);

            // Symlink leaf and user-owned symlinked parent dir must be rejected.
            let target = dir.0.join("untouched.png");
            std::fs::write(&target, b"KEEP").unwrap();
            let leaf_link = dir.0.join("link.png");
            std::os::unix::fs::symlink(&target, &leaf_link).unwrap();
            assert!(write_png_atomic(&leaf_link, 2, 2, rgba.clone()).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"KEEP");

            let real_dir = dir.0.join("real-cap");
            let nested = real_dir.join("sub");
            std::fs::create_dir_all(&nested).unwrap();
            let dir_link = dir.0.join("link-cap");
            std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
            assert!(verify_capture_target_path(&dir_link.join("a.png")).is_err());

            // World-writable symlinked ancestor rejected; private 0o700 euid-owned ancestor allowed.
            std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(verify_capture_target_path(&dir_link.join("sub").join("a.png")).is_err());
            std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            write_png_atomic(&dir_link.join("sub").join("a.png"), 2, 2, rgba)
                .expect("private euid-owned symlinked ancestor should succeed");
            assert!(nested.join("a.png").is_file());

            // Root sticky `/tmp` must be accepted for atomic capture output (`stagectl shot /tmp/out.png`).
            let tmp_shot = std::env::temp_dir()
                .join(format!("glyph-stage-shot-check-{}.png", std::process::id()));
            verify_capture_target_path(&tmp_shot)
                .expect("stagectl shot /tmp/<file>.png must succeed");
        }
    }

    #[test]
    fn titlebar_cache_reuses_arc_when_unchanged_and_invalidates_on_mutation() {
        let dir = ScratchDir::new("tb-cache");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let out_id = *app.wm.outputs.keys().next().expect("output");
        let group = app.terms.local.clone();
        let (win1, _) = app
            .open_terminal_window(
                group,
                "tb-1".into(),
                Some("alpha".into()),
                "waiting",
                glyph_wm::SplitPlacement::Default,
                true,
            )
            .expect("win1");

        let p1 = app.prepare_base_windows(out_id);
        let p2 = app.prepare_base_windows(out_id);
        assert_eq!(p1.len(), 1);
        assert!(
            Arc::ptr_eq(&p1[0].title_bar, &p2[0].title_bar),
            "unchanged window must reuse cached title bar Arc<UiDrawList>"
        );
        assert!(
            Arc::ptr_eq(&p2[0].title_bar, &app.window_titlebars[&win1]),
            "window_titlebars map must share the same Arc without cloning"
        );

        // Title change invalidates cache.
        app.wm.windows.get_mut(&win1).unwrap().title = "beta".to_owned();
        let p3 = app.prepare_base_windows(out_id);
        assert!(!Arc::ptr_eq(&p2[0].title_bar, &p3[0].title_bar));

        // Unchanged second pass hits cache again.
        let p4 = app.prepare_base_windows(out_id);
        assert!(Arc::ptr_eq(&p3[0].title_bar, &p4[0].title_bar));

        // Focus flip invalidates cache.
        app.wm.windows.get_mut(&win1).unwrap().flags.focused = false;
        let p5 = app.prepare_base_windows(out_id);
        assert!(!Arc::ptr_eq(&p4[0].title_bar, &p5[0].title_bar));

        // Config generation bump invalidates cache.
        app.config_gen = app.config_gen.saturating_add(1);
        let p6 = app.prepare_base_windows(out_id);
        assert!(!Arc::ptr_eq(&p5[0].title_bar, &p6[0].title_bar));
    }

    #[test]
    fn occlusion_skips_render_clears_redraw_and_unocclude_schedules_only_that_output() {
        let dir = ScratchDir::new("occluded-per-output");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let out_a = *app.wm.outputs.keys().next().expect("output A");
        let (out_b, _) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
        app.install_output_hud_layers(out_a);
        app.install_output_hud_layers(out_b);
        app.screens.register_test_output(out_a, (1280, 800));
        app.screens.register_test_output(out_b, (1280, 800));
        app.drain_wm_effects();

        app.screens.mark_redraw(out_a);
        app.screens.mark_redraw(out_b);
        assert!(app.screens.needs_redraw(out_a) && app.screens.needs_redraw(out_b));

        // Occluding Output A sets occluded, clears A's needs_redraw, and leaves Output B intact.
        app.on_output_occluded(out_a, true);
        assert!(app.screens.is_occluded(out_a));
        assert!(!app.screens.is_occluded(out_b));
        assert!(!app.screens.needs_redraw(out_a));
        assert!(app.screens.needs_redraw(out_b));

        // Further redraw requests while A is occluded skip A completely while still marking B.
        let req_a_before = app.screens.redraw_requests(out_a);
        let req_b_before = app.screens.redraw_requests(out_b);
        app.screens.mark_redraw(out_a);
        app.screens.mark_redraw_all();
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_a_before);
        assert!(app.screens.needs_redraw(out_b));
        assert_eq!(app.screens.redraw_requests(out_b), req_b_before + 1);

        // Even if a queued RedrawRequested arrives for occluded Output A, render_output returns
        // before presentation forward pass / get_current_texture() and clears needs_redraw.
        if let Some(st) = app.screens.draw_state_mut(out_a) {
            st.needs_redraw = true;
        }
        assert!(app.outputs[&out_a].hit_regions.is_empty());
        app.render_output(out_a);
        assert!(
            !app.screens.needs_redraw(out_a),
            "render_output on occluded output must clear needs_redraw"
        );
        assert!(
            app.outputs[&out_a].hit_regions.is_empty(),
            "occluded render_output must return before presentation forward pass and acquire"
        );

        // Un-occluding Output A clears occluded and schedules a redraw ONLY on Output A.
        app.screens.clear_redraw(out_b);
        let req_a_unocc = app.screens.redraw_requests(out_a);
        let req_b_unocc = app.screens.redraw_requests(out_b);
        app.on_output_occluded(out_a, false);
        assert!(!app.screens.is_occluded(out_a));
        assert!(app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_a_unocc + 1);
        assert!(!app.screens.needs_redraw(out_b));
        assert_eq!(app.screens.redraw_requests(out_b), req_b_unocc);

        // Non-occluded render_output with missing GPU runs forward pass and clears needs_redraw.
        app.render_output(out_a);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(
            !app.outputs[&out_a].hit_regions.is_empty(),
            "un-occluded render_output must proceed past preflight"
        );
    }

    #[test]
    fn failed_acquires_and_zero_size_clear_redraw_and_retry_only_when_renderable() {
        let dir = ScratchDir::new("failed-acquire-and-zero");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let out_a = *app.wm.outputs.keys().next().expect("output A");
        app.screens.register_test_output(out_a, (1280, 800));

        // 1. 0x0 size early return clears needs_redraw and suppresses redraw scheduling.
        app.screens.set_test_inner_size(out_a, (0, 0));
        if let Some(st) = app.screens.draw_state_mut(out_a) {
            st.needs_redraw = true;
        }
        let req0 = app.screens.redraw_requests(out_a);
        assert_eq!(app.render_output_preflight(out_a), None);
        assert!(!app.screens.needs_redraw(out_a));
        app.screens.mark_redraw(out_a);
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req0);

        // 2. Restore visible non-zero size -> `Occluded` and `Validation` both enter
        //    `acquire_hold` (0 Hz, no spin, `is_renderable() == false`). Per R4, `Occluded`
        //    does NOT arm `reconfigure_before_retry`, while `Validation` DOES.
        app.screens.set_test_inner_size(out_a, (1280, 800));
        app.screens.mark_redraw(out_a);
        assert!(app.screens.needs_redraw(out_a));
        let req_before_occ = app.screens.redraw_requests(out_a);
        let occ = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Occluded)
            .expect("renderable output runs forward pass");
        assert_eq!(
            occ,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(
            app.screens.acquire_hold_cause(out_a),
            Some(AcquireHoldCause::Occluded)
        );
        assert!(!app.screens.is_output_renderable(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_before_occ);
        // While acquire-held, damage (`mark_redraw`) is suppressed just like occlusion.
        app.screens.mark_redraw(out_a);
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_before_occ);

        // Un-occlude + present clears hold WITHOUT forcing a pre-acquire surface reconfigure (R4).
        app.on_output_occluded(out_a, false);
        assert!(app.screens.needs_redraw(out_a));
        let pre_reconf0 = app.screens.pre_acquire_reconfigures(out_a);
        app.present_output_for_test(out_a);
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            pre_reconf0,
            "R4: un-occluding from AcquireHoldCause::Occluded must not reconfigure surface"
        );
        assert!(!app.screens.is_acquire_held(out_a));

        app.screens.mark_redraw(out_a);
        let req_before_val = app.screens.redraw_requests(out_a);
        let val = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Validation)
            .expect("renderable output runs forward pass");
        assert_eq!(
            val,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(
            app.screens.acquire_hold_cause(out_a),
            Some(AcquireHoldCause::Validation)
        );
        assert_eq!(app.screens.redraw_requests(out_a), req_before_val);

        // Recover via OS redraw + present -> `Validation` DOES reconfigure before acquire (R2/R4).
        let pre_reconf_val = app.screens.pre_acquire_reconfigures(out_a);
        app.present_output_for_test(out_a);
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            pre_reconf_val + 1
        );
        assert!(!app.screens.is_acquire_held(out_a));

        // 3. `Outdated` explicitly reaches `classify_surface_acquire` on a renderable output and
        //    maps to `AcquireOutcome::Outdated` (reconfiguring + retrying, NOT `Validation`).
        let req_before_outdated = app.screens.redraw_requests(out_a);
        let outdated_visible = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Outdated)
            .expect("renderable output runs forward pass");
        assert_eq!(
            outdated_visible,
            AcquireRecovery {
                reconfigure: true,
                request_redraw: true,
            }
        );
        assert!(!app.screens.is_acquire_held(out_a));
        assert!(app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_before_outdated + 1);

        // Second reconfigure (`Lost`) uses the remaining retry slot, then the third gives up
        // and enters `acquire_hold = Some(AcquireHoldCause::Lost)`.
        let lost_visible = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Lost)
            .expect("renderable output runs forward pass");
        assert_eq!(
            lost_visible,
            AcquireRecovery {
                reconfigure: true,
                request_redraw: true,
            }
        );
        assert!(!app.screens.is_acquire_held(out_a));
        let lost_give_up = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Lost)
            .expect("renderable output runs forward pass");
        assert_eq!(
            lost_give_up,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert_eq!(
            app.screens.acquire_hold_cause(out_a),
            Some(AcquireHoldCause::Lost)
        );
        assert!(!app.screens.needs_redraw(out_a));

        // 4. Lost | Outdated when occluded -> preflight returns None before snapshot/acquire;
        //    direct `finish_failed_acquire` also suppresses reconfigure and redraw.
        app.present_output_for_test(out_a);
        app.on_output_occluded(out_a, true);
        let req_occluded = app.screens.redraw_requests(out_a);
        assert_eq!(
            app.render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Lost),
            None
        );
        let lost_occluded = app.finish_failed_acquire(out_a, AcquireOutcome::Lost);
        assert_eq!(
            lost_occluded,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_occluded);

        // 5. Lost | Outdated when 0x0 -> preflight returns None; direct `finish_failed_acquire`
        //    suppresses reconfigure and redraw.
        app.on_output_occluded(out_a, false);
        app.screens.set_test_inner_size(out_a, (0, 0));
        let req_zero = app.screens.redraw_requests(out_a);
        assert_eq!(
            app.render_output_acquire_failure_for_test(
                out_a,
                wgpu::CurrentSurfaceTexture::Outdated
            ),
            None
        );
        let lost_zero = app.finish_failed_acquire(out_a, AcquireOutcome::Outdated);
        assert_eq!(
            lost_zero,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_zero);
    }

    #[test]
    fn lost_reconfigure_retries_are_bounded_and_timeout_retries_without_hold() {
        let mut state = crate::screens::OutputDrawState::new((1280, 800));
        let mut logs = Vec::new();
        let mut retried = 0u32;
        let mut held = 0u32;
        for i in 0..1_000u32 {
            let rec = handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs);
            if i < u32::from(MAX_ACQUIRE_RECONFIGURE_RETRIES) {
                assert_eq!(
                    rec,
                    AcquireRecovery {
                        reconfigure: true,
                        request_redraw: true,
                    },
                    "initial Outdated attempt {i} must reconfigure and retry"
                );
                assert!(state.needs_redraw);
                assert!(!state.is_acquire_held());
                retried += 1;
            } else {
                assert_eq!(
                    rec,
                    AcquireRecovery {
                        reconfigure: false,
                        request_redraw: false,
                    },
                    "exhausted Outdated attempt {i} must hold without spinning"
                );
                assert!(!state.needs_redraw);
                assert_eq!(state.acquire_hold, Some(AcquireHoldCause::Outdated));
                assert!(state.reconfigure_before_retry);
                assert!(!state.is_renderable());
                held += 1;
            }
        }
        assert_eq!(retried, u32::from(MAX_ACQUIRE_RECONFIGURE_RETRIES));
        assert_eq!(held, 1_000 - u32::from(MAX_ACQUIRE_RECONFIGURE_RETRIES));
        assert_eq!(
            logs,
            vec![AcquireLogEvent::HoldEntered {
                cause: AcquireHoldCause::Outdated
            }],
            "HoldEntered must log strictly once on None -> Some(Outdated)"
        );
        assert!(!state.needs_redraw);

        // Once held, a recovery retry tries strictly ONCE with `reconfigure_before_acquire` set
        // per cause (`true` for Lost/Outdated/Validation, `false` for Occluded), and immediately
        // re-enters `acquire_hold` on any non-transient failure (`Lost`, `Outdated`, `Validation`,
        // `Occluded`).
        for (outcome, expected_cause) in [
            (AcquireOutcome::Lost, AcquireHoldCause::Lost),
            (AcquireOutcome::Outdated, AcquireHoldCause::Outdated),
            (AcquireOutcome::Validation, AcquireHoldCause::Validation),
            (AcquireOutcome::Occluded, AcquireHoldCause::Occluded),
        ] {
            let prev_cause = state.acquire_hold.expect("held");
            let want_reconf = prev_cause.needs_reconfigure_before_retry();
            let (redraw, ev) = state.request_acquire_recovery_retry("input", false);
            assert!(redraw);
            assert_eq!(
                ev,
                Some(AcquireLogEvent::HoldLeft {
                    cause: prev_cause,
                    trigger: "input",
                })
            );
            assert!(!state.is_acquire_held());
            assert!(state.acquire_retry_once);
            assert_eq!(state.reconfigure_before_retry, want_reconf);
            logs.clear();
            let preflight =
                begin_output_render(&mut state, &mut logs).expect("recovery retry runs");
            assert_eq!(
                preflight.reconfigure_before_acquire, want_reconf,
                "R2/R4 pre-acquire reconfigure mismatch for prev_cause={prev_cause:?}"
            );
            assert_eq!(
                handle_acquire_failure(&mut state, outcome, &mut logs),
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: false,
                },
                "failed recovery retry ({outcome:?}) must immediately re-enter hold"
            );
            assert_eq!(state.acquire_hold, Some(expected_cause));
            assert!(!state.acquire_retry_once);
            assert_eq!(
                state.reconfigure_before_retry,
                expected_cause.needs_reconfigure_before_retry()
            );
            assert!(!state.needs_redraw);
            assert_eq!(
                logs,
                vec![AcquireLogEvent::HoldEntered {
                    cause: expected_cause
                }]
            );
        }

        // G1: `Timeout` during `acquire_retry_once` (from `Outdated`) retries without entering
        // hold and does NOT clear `acquire_retry_once`, so a subsequent `Outdated` still goes
        // straight back to hold!
        let _ = state.note_presented();
        logs.clear();
        let _ = handle_acquire_failure(&mut state, AcquireOutcome::Validation, &mut logs);
        assert_eq!(state.acquire_hold, Some(AcquireHoldCause::Validation));
        assert_eq!(state.consecutive_acquire_reconfigures, 0);
        logs.clear();
        let os_preflight = begin_output_render(&mut state, &mut logs).expect("OS redraw retries");
        assert!(os_preflight.reconfigure_before_acquire);
        assert_eq!(
            logs,
            vec![AcquireLogEvent::HoldLeft {
                cause: AcquireHoldCause::Validation,
                trigger: "os_redraw",
            }]
        );
        assert!(!state.is_acquire_held() && state.acquire_retry_once);
        logs.clear();
        for n in 1..=3u32 {
            assert_eq!(
                handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs),
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: true,
                }
            );
            assert!(!state.is_acquire_held());
            assert!(state.acquire_retry_once);
            assert_eq!(state.consecutive_acquire_timeouts, n);
        }
        assert_eq!(
            logs,
            vec![
                AcquireLogEvent::Timeout {
                    consecutive_timeouts: 1
                },
                AcquireLogEvent::Timeout {
                    consecutive_timeouts: 2
                },
            ],
            "R5: Timeout warnings log only on powers of two (1, 2; not 3)"
        );
        // Now `Outdated` hits while `consecutive_acquire_reconfigures == 0` AND
        // `acquire_retry_once == true` (Q4 Gap 4): ends timeout run and goes STRAIGHT to hold!
        logs.clear();
        assert_eq!(
            handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs),
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert_eq!(state.acquire_hold, Some(AcquireHoldCause::Outdated));
        assert_eq!(state.consecutive_acquire_timeouts, 0);
        assert_eq!(
            logs,
            vec![
                AcquireLogEvent::TimeoutRunEnded {
                    consecutive_timeouts: 3,
                    ended_by: "outdated",
                },
                AcquireLogEvent::HoldEntered {
                    cause: AcquireHoldCause::Outdated,
                },
            ]
        );

        // G1: `Timeout` NEVER resets `consecutive_acquire_reconfigures`, so alternating
        // `Outdated` / `Timeout` still bounds `Outdated` to `MAX_ACQUIRE_RECONFIGURE_RETRIES`.
        let _ = state.note_presented();
        assert!(
            !state.is_acquire_held()
                && !state.acquire_retry_once
                && !state.reconfigure_before_retry
        );
        assert_eq!(state.consecutive_acquire_reconfigures, 0);
        assert_eq!(state.consecutive_acquire_timeouts, 0);

        logs.clear();
        let _ = handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs);
        let _ = handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs);
        assert_eq!(state.consecutive_acquire_reconfigures, 1);
        assert_eq!(state.consecutive_acquire_timeouts, 1);
        let _ = handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs);
        assert_eq!(state.consecutive_acquire_reconfigures, 2);
        assert_eq!(state.consecutive_acquire_timeouts, 0);
        // Next `Outdated` exceeds bound and enters hold.
        assert_eq!(
            handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs),
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert_eq!(state.acquire_hold, Some(AcquireHoldCause::Outdated));

        // Successful present resets hold and both counters, emitting `TimeoutRunEnded("presented")`.
        let _ = state.note_presented();
        assert!(!state.is_acquire_held() && !state.reconfigure_before_retry);
        assert_eq!(state.consecutive_acquire_reconfigures, 0);
        assert_eq!(state.consecutive_acquire_timeouts, 0);
        logs.clear();
        for _ in 0..10 {
            assert_eq!(
                handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs),
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: true,
                }
            );
        }
        assert!(!state.is_acquire_held());
        assert_eq!(state.consecutive_acquire_timeouts, 10);
        assert_eq!(
            logs,
            vec![
                AcquireLogEvent::Timeout {
                    consecutive_timeouts: 1
                },
                AcquireLogEvent::Timeout {
                    consecutive_timeouts: 2
                },
                AcquireLogEvent::Timeout {
                    consecutive_timeouts: 4
                },
                AcquireLogEvent::Timeout {
                    consecutive_timeouts: 8
                },
            ]
        );
        let presented_logs: Vec<_> = state.note_presented().into_iter().flatten().collect();
        assert_eq!(
            presented_logs,
            vec![AcquireLogEvent::TimeoutRunEnded {
                consecutive_timeouts: 10,
                ended_by: "presented",
            }]
        );
        assert_eq!(state.consecutive_acquire_reconfigures, 0);
        assert_eq!(state.consecutive_acquire_timeouts, 0);

        // Non-held un-occlude also resets reconfigure retries and ends any timeout run.
        logs.clear();
        let _ = handle_acquire_failure(&mut state, AcquireOutcome::Lost, &mut logs);
        let _ = handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs);
        let (eff, occ_events) = state.set_occluded(false);
        assert!(eff.request_redraw);
        assert_eq!(
            occ_events.into_iter().flatten().collect::<Vec<_>>(),
            vec![AcquireLogEvent::TimeoutRunEnded {
                consecutive_timeouts: 1,
                ended_by: "unoccluded",
            }]
        );
        assert_eq!(state.consecutive_acquire_reconfigures, 0);
        assert_eq!(state.consecutive_acquire_timeouts, 0);

        // `consecutive_acquire_timeouts` is `u32`: long stalls surpass 255 and log at 256.
        logs.clear();
        for _ in 0..300 {
            let rec = handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs);
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: true,
                }
            );
        }
        assert_eq!(state.consecutive_acquire_timeouts, 300);
        assert_eq!(
            logs,
            [1, 2, 4, 8, 16, 32, 64, 128, 256]
                .into_iter()
                .map(|n| AcquireLogEvent::Timeout {
                    consecutive_timeouts: n
                })
                .collect::<Vec<_>>()
        );
        let _ = state.note_presented();

        // R4: `on_resized(..., already_reconfigured = true)` skips pre-acquire reconfigure,
        // while `already_reconfigured = false` preserves it for Lost/Outdated/Validation only.
        let _ = state.enter_acquire_hold(AcquireHoldCause::Outdated);
        let (eff, _) = state.on_resized((1400, 900), false, true);
        assert!(eff.request_redraw);
        assert!(!state.reconfigure_before_retry);
        let _ = state.enter_acquire_hold(AcquireHoldCause::Outdated);
        let (eff, _) = state.on_resized((1400, 900), true, false);
        assert!(eff.request_redraw);
        assert!(state.reconfigure_before_retry);
        let _ = state.enter_acquire_hold(AcquireHoldCause::Occluded);
        let (eff, _) = state.on_resized((1400, 900), true, false);
        assert!(eff.request_redraw);
        assert!(!state.reconfigure_before_retry);
    }

    #[test]
    fn deferred_frame_latency_reconfigures_in_begin_output_render_and_clears_on_resize() {
        let dir = ScratchDir::new("deferred-frame-latency");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let out_a = *app.wm.outputs.keys().next().expect("output A");
        app.screens.register_test_output(out_a, (1280, 800));
        let t0 = Instant::now();
        app.screens
            .set_test_output_pacing(out_a, true, std::time::Duration::from_micros(16_667));
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        assert!(app.screens.next_slot(out_a).is_some());
        assert!(!app.screens.is_reconfigure_pending(out_a));

        // 1. Occluded output: `set_frame_latency` clears `next_slot` and latches
        //    `reconfigure_pending`; `begin_output_render` while occluded skips and preserves it;
        //    un-occluding + presenting consumes it right before acquire (exactly once).
        app.on_output_occluded(out_a, true);
        assert!(app.screens.set_frame_latency(None, 1));
        assert_eq!(app.screens.next_slot(out_a), None);
        assert!(app.screens.is_reconfigure_pending(out_a));
        assert_eq!(app.render_output_preflight(out_a), None);
        assert!(
            app.screens.is_reconfigure_pending(out_a),
            "non-renderable preflight must preserve reconfigure_pending"
        );

        let reconf_before = app.screens.pre_acquire_reconfigures(out_a);
        app.on_output_occluded(out_a, false);
        assert!(app.screens.is_reconfigure_pending(out_a));
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            reconf_before + 1,
            "begin_output_render must consume reconfigure_pending before acquire"
        );
        assert!(!app.screens.is_reconfigure_pending(out_a));
        // Next present must NOT reconfigure again.
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            reconf_before + 1
        );

        // 2. `0x0` output: `set_frame_latency` latches `reconfigure_pending`, and a non-zero
        //    resize (`ScreenSet::resize`, `already_reconfigured = true`) clears it without a
        //    redundant second reconfigure in `begin_output_render`.
        app.on_output_resized_for_test(out_a, (0, 0), None);
        assert!(app.screens.set_frame_latency(None, 3));
        assert!(app.screens.is_reconfigure_pending(out_a));
        assert_eq!(app.render_output_preflight(out_a), None);
        assert!(app.screens.is_reconfigure_pending(out_a));

        let reconf_before_resize = app.screens.pre_acquire_reconfigures(out_a);
        app.on_output_resized_for_test(out_a, (1280, 800), None);
        assert!(
            !app.screens.is_reconfigure_pending(out_a),
            "non-zero resize must clear reconfigure_pending"
        );
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            reconf_before_resize,
            "already-reconfigured resize must not trigger a second pre-acquire reconfigure"
        );

        // 3. `0x0` output restored WITHOUT a resize event (live size returns non-zero before
        //    `RedrawRequested`): `begin_output_render` consumes `reconfigure_pending`.
        app.screens.set_test_inner_size(out_a, (0, 0));
        assert!(app.screens.set_frame_latency(None, 1));
        assert!(app.screens.is_reconfigure_pending(out_a));
        app.screens.set_test_inner_size(out_a, (1280, 800));
        let reconf_before_direct = app.screens.pre_acquire_reconfigures(out_a);
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            reconf_before_direct + 1
        );
        assert!(!app.screens.is_reconfigure_pending(out_a));

        // 4. `acquire_hold = Some(AcquireHoldCause::Occluded)`: `reconfigure_before_retry` is
        //    `false` per R4, but a deferred `set_frame_latency` latches `reconfigure_pending`,
        //    survives `AcquireHoldCause::Occluded` recovery retries, and reconfigures right
        //    before `get_current_texture()` in `begin_output_render`.
        let _ = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Occluded)
            .expect("enters Occluded acquire hold");
        assert_eq!(
            app.screens.acquire_hold_cause(out_a),
            Some(AcquireHoldCause::Occluded)
        );
        assert!(app.screens.set_frame_latency(None, 2));
        assert!(app.screens.is_reconfigure_pending(out_a));

        // Un-occlude arms an Occluded recovery retry (`reconfigure_before_retry == false`),
        // preserving `reconfigure_pending == true` until `begin_output_render` runs.
        let reconf_before_held = app.screens.pre_acquire_reconfigures(out_a);
        app.on_output_occluded(out_a, false);
        assert!(app.screens.is_reconfigure_pending(out_a));
        let mut logs = Vec::new();
        let preflight = begin_output_render(
            app.screens.draw_state_mut(out_a).expect("draw state"),
            &mut logs,
        )
        .expect("renderable retry runs");
        assert!(
            preflight.reconfigure_before_acquire,
            "Occluded hold recovery must still apply deferred frame_latency reconfigure"
        );
        assert!(!app.screens.is_reconfigure_pending(out_a));
        // Confirm full `present_output_at_for_test` path increments `pre_acquire_reconfigures`
        // when triggered directly by OS redraw out of `AcquireHoldCause::Occluded`.
        let _ = app.screens.draw_state_mut(out_a).map(|st| {
            let _ = st.enter_acquire_hold(AcquireHoldCause::Occluded);
        });
        assert!(app.screens.set_frame_latency(None, 3));
        assert!(app.screens.is_reconfigure_pending(out_a));
        assert!(app.present_output_at_for_test(out_a, t0).is_some());
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            reconf_before_held + 1
        );
        assert!(!app.screens.is_reconfigure_pending(out_a));
    }
}
