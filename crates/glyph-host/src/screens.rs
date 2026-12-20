//! Multi-output display host tracking 1..N `winit::window::Window`s, `wgpu::Surface`s,
//! and per-output `Depth32Float` textures on a single shared [`GpuContext`] and
//! [`glyph_compose::StageCompositor`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use glam::Vec3;
use glyph_compose::{StageCamera, STAGE_DEPTH_FORMAT};
use glyph_gpu::gpu::GpuContext;
use glyph_wm::OutputId;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowId as WinitWindowId};

use crate::live_config::MacosOptionAsAlt;

/// Smooth exponential camera convergence rate (1/seconds).
pub const CAMERA_LERP_RATE: f32 = 14.0;
/// Snap threshold for pixel/world-unit camera coordinates (`target.{x,y,z}`, `distance`).
pub const CAMERA_POS_EPS: f32 = 0.25;
/// Snap threshold for unit-scale camera angles and zoom (`zoom`, `yaw`, `pitch`, `fov_y`).
pub const CAMERA_ANGLE_EPS: f32 = 1e-3;
/// Fallback animation frame interval when a display reports no refresh rate (e.g. headless or
/// virtual compositors): 120 Hz.
pub const DEFAULT_ANIM_FRAME_INTERVAL: Duration = Duration::from_nanos(8_333_333);

/// Validate a live-configured camera convergence rate (must be finite and strictly positive).
pub fn validate_camera_lerp_rate(rate: f32) -> Result<(), String> {
    if !rate.is_finite() || rate <= 0.0 {
        return Err(format!(
            "camera_lerp_rate must be finite and > 0 (got {rate})"
        ));
    }
    Ok(())
}

/// Per-output visibility, occlusion, acquire-hold, and redraw scheduling state.
///
/// Single source of truth for `needs_redraw`, `occluded`, and `acquire_held` across every open
/// output, driven by the exact same methods in live windowed runs and headless unit tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputDrawState {
    pub needs_redraw: bool,
    pub occluded: bool,
    pub inner_size: (u32, u32),
    pub redraw_requests: u64,
    /// Consecutive `CurrentSurfaceTexture::Timeout` results since the last successful present
    /// (or non-held resize / un-occlude). Bounds transient timeout retries without spinning.
    pub consecutive_acquire_timeouts: u8,
    /// Consecutive `CurrentSurfaceTexture::{Lost, Outdated}` reconfigure retries since the last
    /// successful present (or non-held resize / un-occlude). Bounds lost-surface retries so an
    /// unrecoverable surface cannot spin at 100% CPU.
    pub consecutive_acquire_reconfigures: u8,
    /// True once swapchain acquire has given up (exhausted bounded retries, `Validation`, or
    /// `CurrentSurfaceTexture::Occluded`). While held, [`Self::is_renderable`] returns `false`
    /// so commits and damage do not ask this output to redraw and its terminals receive no
    /// grants, holding at 0 Hz until a recovery event arms a single reconfiguring retry.
    pub acquire_held: bool,
    /// True while a single recovery retry from [`Self::acquire_held`] is armed or in flight.
    /// Ensures that if that retry still fails on any acquire outcome, `handle_acquire_failure`
    /// immediately returns to `acquire_held` without scheduling another retry.
    pub acquire_retry_once: bool,
    /// True when the next `render_output` must reconfigure the swapchain surface *before*
    /// calling `get_current_texture()` (allowing an `Outdated` surface that gave up past its
    /// retry bound to recover on the very first recovery retry).
    pub reconfigure_before_retry: bool,
    /// Number of pre-acquire recovery reconfigures executed on this output.
    pub pre_acquire_reconfigures: u64,
}

impl OutputDrawState {
    #[must_use]
    pub const fn new(inner_size: (u32, u32)) -> Self {
        Self {
            needs_redraw: inner_size.0 > 0 && inner_size.1 > 0,
            occluded: false,
            inner_size,
            redraw_requests: 0,
            consecutive_acquire_timeouts: 0,
            consecutive_acquire_reconfigures: 0,
            acquire_held: false,
            acquire_retry_once: false,
            reconfigure_before_retry: false,
            pre_acquire_reconfigures: 0,
        }
    }

    /// Reset all bounded swapchain acquire retry counters (called on successful present, or
    /// non-held resize / un-occlude — never on another failed acquire or when leaving hold).
    pub fn reset_acquire_retries(&mut self) {
        self.consecutive_acquire_timeouts = 0;
        self.consecutive_acquire_reconfigures = 0;
    }

    /// Whether this output is visible, non-zero, and not held after an acquire give-up, so
    /// damage may schedule redraws and terminals may settle credit on it.
    #[must_use]
    pub const fn is_renderable(&self) -> bool {
        !self.occluded && !self.acquire_held && self.inner_size.0 > 0 && self.inner_size.1 > 0
    }

    /// Enter acquire-held state after swapchain acquire gives up: clears `needs_redraw` and
    /// any pending single-shot retry, suppresses future redraws and terminal grants
    /// (`is_renderable()` becomes `false`), and arms `reconfigure_before_retry` so the next
    /// recovery retry reconfigures before acquiring.
    pub fn enter_acquire_hold(&mut self) {
        self.acquire_held = true;
        self.acquire_retry_once = false;
        self.reconfigure_before_retry = true;
        self.needs_redraw = false;
    }

    /// If this output is held after an acquire give-up and is otherwise visible & non-zero,
    /// release hold for a single reconfiguring recovery retry and schedule a redraw. Does NOT
    /// reset bounded retry counters (only [`Self::note_presented`] resets them after a frame
    /// actually presents). Returns `true` when the OS window should receive `request_redraw()`.
    pub fn request_acquire_recovery_retry(&mut self) -> bool {
        if !self.acquire_held || self.occluded || self.inner_size.0 == 0 || self.inner_size.1 == 0 {
            return false;
        }
        self.acquire_held = false;
        self.acquire_retry_once = true;
        self.reconfigure_before_retry = true;
        self.mark_redraw()
    }

    /// Mark this output dirty and report whether the OS window should receive `request_redraw()`.
    /// Occluded, zero-sized, or acquire-held outputs are never scheduled so `needs_redraw`
    /// cannot stay stuck `true` and poison `defer_paced_anim` or loop failing acquires.
    pub fn mark_redraw(&mut self) -> bool {
        if !self.is_renderable() {
            self.needs_redraw = false;
            return false;
        }
        self.needs_redraw = true;
        self.redraw_requests = self.redraw_requests.wrapping_add(1);
        true
    }

    /// Apply a physical resize or scale-factor change (`WindowEvent::Resized` /
    /// `WindowEvent::ScaleFactorChanged`). Returns `true` when the OS window should receive
    /// `request_redraw()`.
    ///
    /// - Zero dimensions clear `needs_redraw` and any armed single-shot retry.
    /// - Non-zero dimensions while `acquire_held` arm a single reconfiguring recovery retry
    ///   (when not occluded) without resetting bounded retry counters.
    /// - Non-zero dimensions while healthy reset bounded retry counters and mark redraw.
    pub fn on_resized(&mut self, inner_size: (u32, u32)) -> bool {
        self.inner_size = inner_size;
        if inner_size.0 == 0 || inner_size.1 == 0 {
            if self.acquire_retry_once {
                self.enter_acquire_hold();
            } else {
                self.needs_redraw = false;
            }
            return false;
        }
        if self.acquire_held {
            return self.request_acquire_recovery_retry();
        }
        if !self.occluded && !self.acquire_retry_once {
            self.reset_acquire_retries();
        }
        self.mark_redraw()
    }

    /// Update occlusion state (`WindowEvent::Occluded`). Returns `true` when the OS window
    /// should receive `request_redraw()` (un-occluded with non-zero size). When un-occluding
    /// an acquire-held output, arms a single reconfiguring recovery retry without resetting
    /// bounded retry counters.
    pub fn set_occluded(&mut self, occluded: bool) -> bool {
        self.occluded = occluded;
        if occluded {
            if self.acquire_retry_once {
                self.enter_acquire_hold();
            } else {
                self.needs_redraw = false;
            }
            false
        } else if self.acquire_held {
            self.request_acquire_recovery_retry()
        } else if self.acquire_retry_once {
            self.mark_redraw()
        } else {
            self.reset_acquire_retries();
            self.mark_redraw()
        }
    }

    /// Clear `needs_redraw` (called on early returns from `render_output`).
    pub fn clear_redraw(&mut self) {
        self.needs_redraw = false;
    }

    /// Record a completed `present()` on this output: clears `needs_redraw`, exits any acquire
    /// hold / single-shot retry state, and resets bounded acquire retry counters so future
    /// transient failures get a fresh retry budget.
    pub fn note_presented(&mut self) {
        self.needs_redraw = false;
        self.acquire_held = false;
        self.acquire_retry_once = false;
        self.reconfigure_before_retry = false;
        self.reset_acquire_retries();
    }
}

/// Per-output swapchain, depth target, and camera state owned by [`ScreenSet`].
pub struct OutputScreen {
    pub window: Arc<Window>,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub depth_view: wgpu::TextureView,
    pub scale_factor: f32,
    pub logical_size: (f32, f32),
    pub camera: StageCamera,
    pub target_camera: StageCamera,
    pub camera_lerp_rate: f32,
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

/// Manages 1..N OS windows / `wgpu::Surface`s mapped bidirectionally to [`OutputId`]s.
pub struct ScreenSet {
    screens: HashMap<OutputId, OutputScreen>,
    draw_states: HashMap<OutputId, OutputDrawState>,
    by_window: HashMap<WinitWindowId, OutputId>,
    preferred_format: Option<wgpu::TextureFormat>,
    camera_lerp_rate: f32,
    #[cfg(target_os = "macos")]
    macos_option_as_alt: MacosOptionAsAlt,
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
            #[cfg(target_os = "macos")]
            macos_option_as_alt: MacosOptionAsAlt::Both,
        }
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

        // Always use hardware-vsynced `Fifo` (guaranteed on every wgpu backend) so animations
        // never spin uncapped at thousands of FPS on Wayland/Vulkan `Mailbox` surfaces.
        let present_mode = wgpu::PresentMode::Fifo;

        let phys = window.inner_size();
        let width = phys.width.max(1);
        let height = phys.height.max(1);
        let scale_factor = (window.scale_factor() as f32).max(0.25);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&gpu.device, &config);

        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, width, height);
        let actual_logical = physical_to_logical((width, height), scale_factor);
        let win_id = window.id();

        let screen = OutputScreen {
            window,
            surface,
            config,
            depth_view,
            scale_factor,
            logical_size: actual_logical,
            camera: initial_camera,
            target_camera: initial_camera,
            camera_lerp_rate: self.camera_lerp_rate,
        };

        self.by_window.insert(win_id, output_id);
        self.screens.insert(output_id, screen);
        self.draw_states
            .insert(output_id, OutputDrawState::new((phys.width, phys.height)));

        Ok((win_id, actual_logical, scale_factor, format))
    }

    /// Resize one output's swapchain and depth buffer, taking a new scale factor when it has
    /// one (a window moved to a monitor of another DPI). A zero size (minimized) only records
    /// the scale and clears any pending redraw so `defer_paced_anim` is never poisoned. Returns
    /// the output, its logical size and its scale.
    pub fn resize(
        &mut self,
        gpu: &GpuContext,
        window_id: WinitWindowId,
        new_size: PhysicalSize<u32>,
        scale_factor: Option<f64>,
    ) -> Option<(OutputId, (f32, f32), f32)> {
        let output_id = *self.by_window.get(&window_id)?;
        let screen = self.screens.get_mut(&output_id)?;
        if let Some(scale) = scale_factor {
            screen.scale_factor = (scale as f32).max(0.25);
        }
        if new_size.width == 0 || new_size.height == 0 {
            self.note_output_resized(output_id, (new_size.width, new_size.height));
            return None;
        }
        screen.reconfigure(gpu, new_size.width, new_size.height);
        let logical = screen.logical_size;
        let scale = screen.scale_factor;
        self.note_output_resized(output_id, (new_size.width, new_size.height));
        Some((output_id, logical, scale))
    }

    /// Update `output_id`'s draw state for a resize or scale-factor change and call
    /// `window.request_redraw()` when the output should draw (or arm a single recovery retry
    /// from `acquire_held`). Shared by [`Self::resize`] and headless tests.
    pub fn note_output_resized(&mut self, output_id: OutputId, inner_size: (u32, u32)) -> bool {
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return false;
        };
        if state.on_resized(inner_size) {
            if let Some(screen) = self.screens.get(&output_id) {
                screen.window.request_redraw();
            }
            true
        } else {
            false
        }
    }

    /// Remove and drop an OS window + surface, returning its [`OutputId`].
    pub fn close_window(&mut self, window_id: WinitWindowId) -> Option<OutputId> {
        let output_id = self.by_window.remove(&window_id)?;
        self.screens.remove(&output_id);
        self.draw_states.remove(&output_id);
        Some(output_id)
    }

    /// Drop every OS window and GPU swapchain surface (called during `ApplicationHandler::exiting`
    /// before winit tears down the display connection).
    pub fn clear(&mut self) {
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
        self.screens.keys().copied().collect()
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

    /// Discrete user input targeted at `output_id`: if that output is held after an acquire
    /// give-up (and is neither occluded nor `0x0`), arm one reconfiguring recovery retry and
    /// call `window.request_redraw()`. No-op when `output_id` is not `acquire_held`.
    pub fn note_output_input_activity(&mut self, output_id: OutputId) -> bool {
        self.sync_inner_size(output_id);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return false;
        };
        if state.request_acquire_recovery_retry() {
            if let Some(screen) = self.screens.get(&output_id) {
                screen.window.request_redraw();
            }
            true
        } else {
            false
        }
    }

    pub fn mark_redraw(&mut self, output_id: OutputId) {
        self.sync_inner_size(output_id);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return;
        };
        if state.mark_redraw() {
            if let Some(screen) = self.screens.get(&output_id) {
                screen.window.request_redraw();
            }
        }
    }

    pub fn mark_redraw_all(&mut self) {
        let ids: Vec<OutputId> = self.draw_states.keys().copied().collect();
        for id in ids {
            self.mark_redraw(id);
        }
    }

    /// Update per-output occlusion (`WindowEvent::Occluded`). Clears `needs_redraw` when
    /// occluded; marks dirty and calls `request_redraw()` when un-occluded with non-zero size.
    pub fn set_occluded(&mut self, output_id: OutputId, occluded: bool) {
        self.sync_inner_size(output_id);
        let Some(state) = self.draw_states.get_mut(&output_id) else {
            return;
        };
        if state.set_occluded(occluded) {
            if let Some(screen) = self.screens.get(&output_id) {
                screen.window.request_redraw();
            }
        }
    }

    /// Clear `output_id`'s pending redraw flag.
    pub fn clear_redraw(&mut self, output_id: OutputId) {
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.clear_redraw();
        }
    }

    /// Record that `output_id` successfully presented a frame.
    pub fn note_output_presented(&mut self, output_id: OutputId) {
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.note_presented();
        }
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

    /// Whether `output_id` is currently held after an acquire give-up (`acquire_held`).
    #[cfg(test)]
    #[must_use]
    pub fn is_acquire_held(&self, output_id: OutputId) -> bool {
        self.draw_states
            .get(&output_id)
            .is_some_and(|s| s.acquire_held)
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

    /// Advance `output_id`'s camera smoothly toward `target_camera`; marks ONLY `output_id`
    /// dirty if it moved.
    pub fn step_camera(&mut self, output_id: OutputId, dt_secs: f32) -> bool {
        let moved = self
            .screens
            .get_mut(&output_id)
            .is_some_and(|s| s.step_camera(dt_secs));
        if moved {
            self.mark_redraw(output_id);
        }
        moved
    }

    /// Snap `output_id`'s camera to `target_camera`; marks ONLY `output_id` dirty if it moved.
    pub fn snap_camera(&mut self, output_id: OutputId) -> bool {
        let moved = self
            .screens
            .get_mut(&output_id)
            .is_some_and(OutputScreen::snap_camera);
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

    /// Override a headless test output's physical `inner_size` (e.g. `(0, 0)` for minimized).
    #[cfg(test)]
    pub fn set_test_inner_size(&mut self, output_id: OutputId, inner_size: (u32, u32)) {
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.inner_size = inner_size;
            if inner_size.0 == 0 || inner_size.1 == 0 {
                if state.acquire_retry_once {
                    state.enter_acquire_hold();
                } else {
                    state.clear_redraw();
                }
            } else if !state.acquire_held && !state.acquire_retry_once {
                state.reset_acquire_retries();
            }
        }
    }

    /// Shortest display refresh interval across open outputs (`MonitorHandle::refresh_rate_millihertz`
    /// clamped to 30–360 Hz; defaults to [`DEFAULT_ANIM_FRAME_INTERVAL`] = 120 Hz when unavailable).
    #[must_use]
    pub fn min_frame_interval(&self) -> Duration {
        let max_mhz = self
            .screens
            .values()
            .filter_map(|s| s.window.current_monitor())
            .filter_map(|m| m.refresh_rate_millihertz())
            .filter(|&mhz| mhz > 0)
            .max();
        frame_interval_from_millihertz(max_mhz)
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

/// Convert an optional monitor refresh rate in millihertz into a clamped frame interval
/// (`30–360 Hz`, defaulting to 120 Hz when unavailable).
#[must_use]
pub(crate) fn frame_interval_from_millihertz(mhz: Option<u32>) -> Duration {
    match mhz.filter(|&v| v > 0) {
        Some(raw) => {
            let clamped = u64::from(raw.clamp(30_000, 360_000));
            Duration::from_nanos(1_000_000_000_000 / clamped)
        }
        None => DEFAULT_ANIM_FRAME_INTERVAL,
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
    fn frame_interval_from_millihertz_clamps_and_defaults_to_120hz() {
        assert_eq!(
            frame_interval_from_millihertz(None),
            DEFAULT_ANIM_FRAME_INTERVAL
        );
        assert_eq!(
            frame_interval_from_millihertz(Some(0)),
            DEFAULT_ANIM_FRAME_INTERVAL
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
}
