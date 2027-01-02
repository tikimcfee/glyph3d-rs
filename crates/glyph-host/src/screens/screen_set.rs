//! Multi-output OS window / `wgpu::Surface` container ([`ScreenSet`]), per-output swapchain
//! wrapper ([`OutputScreen`]), and swapchain / display-metric configuration helpers.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glyph_compose::{StageCamera, STAGE_DEPTH_FORMAT};
use glyph_gpu::gpu::GpuContext;
use glyph_wm::OutputId;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{UserAttentionType, Window, WindowId as WinitWindowId};

#[cfg(test)]
use super::camera::TestOutputCamera;
use super::camera::{
    default_camera_for_viewport, snap_camera_to_target, CameraAnimParams, CameraSpringState,
    CAMERA_LERP_RATE,
};
use super::draw_state::{log_acquire_event, OutputDrawState};
use super::{OutputSyncMode, SyncEffect, DEFAULT_REFRESH_INTERVAL};
use crate::app::HostUserEvent;
use crate::live_config::MacosOptionAsAlt;
use crate::macos_traffic_lights::{
    apply_macos_traffic_lights, is_macos_native_fullscreen, TrafficLightLayout,
    TrafficLightWindowState,
};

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

/// Per-output swapchain, depth target, display-sync handle, and camera state owned by [`ScreenSet`].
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
    pub(super) camera_anim: CameraAnimParams,
    pub(super) camera_springs: CameraSpringState,
    /// User's orbited 3D perspective distance saved on entering Fit-All Overview (`Mod+G`) so
    /// exiting Fit-All restores the custom orbit distance instead of sticking at `fit_all_distance`.
    pub pre_fit_all_distance: Option<f32>,
    /// Measured macOS native traffic-light clearance and native-fullscreen transition tracking.
    pub traffic_lights: TrafficLightWindowState,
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

    /// Advance `camera` smoothly toward `target_camera` via velocity-conserving spring physics
    /// and zero-pop `Ortho <-> Perspective` handoffs; returns `true` if the camera moved.
    pub fn step_camera(&mut self, dt_secs: f32) -> bool {
        self.camera_springs.step_camera(
            &mut self.camera,
            &self.target_camera,
            self.logical_size,
            dt_secs,
            self.camera_anim,
        )
    }

    /// Snap `camera` immediately to `target_camera`, clearing any residual spring velocity.
    pub fn snap_camera(&mut self) -> bool {
        let changed = snap_camera_to_target(&mut self.camera, &self.target_camera);
        let had_vel = self
            .camera_springs
            .needs_step(&self.camera, &self.target_camera);
        self.camera_springs.snap(&self.camera);
        changed || had_vel
    }

    /// Seed straight-on perspective from live Ortho without a Frame-0 pop, conserving target and
    /// zoom velocities.
    pub fn seed_perspective_from_ortho(&mut self) -> bool {
        self.camera_springs.seed_perspective_from_ortho(
            &mut self.camera,
            &self.target_camera,
            self.logical_size,
            self.camera_anim.spring,
        )
    }

    /// Shift live camera, target camera, and in-flight target springs uniformly by `+delta`.
    pub fn shift_camera_origin(&mut self, delta: glam::Vec3) {
        self.camera.target += delta;
        self.target_camera.target += delta;
        self.camera_springs.shift_target_origin(delta);
    }

    /// Reset orbit/zoom parameters back to clean defaults for the current logical viewport.
    pub fn reset_camera(&mut self) {
        let proj = self.target_camera.projection;
        let mut reset = default_camera_for_viewport(self.logical_size);
        reset.projection = proj;
        self.target_camera = reset;
        self.pre_fit_all_distance = None;
    }
}

/// Manages 1..N OS windows / `wgpu::Surface`s mapped bidirectionally to [`OutputId`]s.
pub struct ScreenSet {
    pub(super) screens: HashMap<OutputId, OutputScreen>,
    pub(super) draw_states: HashMap<OutputId, OutputDrawState>,
    by_window: HashMap<WinitWindowId, OutputId>,
    preferred_format: Option<wgpu::TextureFormat>,
    pub(super) camera_lerp_rate: f32,
    pub(super) camera_anim: CameraAnimParams,
    frame_latency: u32,
    /// Scoped tick timestamp active during `StageApp::tick_frame(now)` so all paced
    /// `mark_redraw` calls inside a tick share `now` deterministically without extra syscalls.
    tick_now: Option<Instant>,
    /// Target macOS traffic-light placement and fallback inset derived from `wm.pad` and
    /// `theme.titlebar_height`.
    traffic_light_layout: TrafficLightLayout,
    #[cfg(not(target_os = "macos"))]
    media_epoch: Instant,
    #[cfg(test)]
    pub(super) test_media_origin: Option<Instant>,
    #[cfg(test)]
    pub(super) test_cameras: HashMap<OutputId, TestOutputCamera>,
    #[cfg(test)]
    pub(super) focus_requests: HashMap<OutputId, usize>,
    #[cfg(test)]
    pub(super) attention_requests: HashMap<OutputId, usize>,
    #[cfg(test)]
    pub(super) can_raise_override: Option<bool>,
    #[cfg(test)]
    pub(crate) test_os_fullscreen: HashMap<OutputId, bool>,
    #[cfg(test)]
    pub(crate) test_os_fullscreen_log: Vec<(OutputId, bool)>,
    #[cfg(test)]
    pub(crate) test_ime_allowed: HashMap<OutputId, bool>,
    #[cfg(test)]
    pub(crate) test_pointer_locked: HashMap<OutputId, bool>,
    #[cfg(test)]
    pub(crate) test_pointer_lock_log: Vec<(OutputId, bool)>,
    #[cfg(test)]
    pub(crate) test_pointer_lock_attempts: usize,
    #[cfg(test)]
    pub(crate) test_pointer_lock_warps: Vec<(OutputId, bool)>,
    #[cfg(test)]
    pub(crate) test_lock_should_fail: bool,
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
            camera_anim: CameraAnimParams::default(),
            frame_latency: clamp_frame_latency(glyph_config::settings().gpu.frame_latency()),
            tick_now: None,
            traffic_light_layout: TrafficLightLayout::default(),
            #[cfg(not(target_os = "macos"))]
            media_epoch: Instant::now(),
            #[cfg(test)]
            test_media_origin: None,
            #[cfg(test)]
            test_cameras: HashMap::new(),
            #[cfg(test)]
            focus_requests: HashMap::new(),
            #[cfg(test)]
            attention_requests: HashMap::new(),
            #[cfg(test)]
            can_raise_override: None,
            #[cfg(test)]
            test_os_fullscreen: HashMap::new(),
            #[cfg(test)]
            test_os_fullscreen_log: Vec::new(),
            #[cfg(test)]
            test_ime_allowed: HashMap::new(),
            #[cfg(test)]
            test_pointer_locked: HashMap::new(),
            #[cfg(test)]
            test_pointer_lock_log: Vec::new(),
            #[cfg(test)]
            test_pointer_lock_attempts: 0,
            #[cfg(test)]
            test_pointer_lock_warps: Vec::new(),
            #[cfg(test)]
            test_lock_should_fail: false,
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

    pub(super) fn media_time_for(&self, now: Instant) -> f64 {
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

    pub(super) fn apply_sync_effect(&self, output_id: OutputId, effect: SyncEffect) {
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
    /// [`crate::output_sync::OutputSyncState`] (no-op on non-macOS or outputs without a display link).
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

    pub(super) fn current_now(&self) -> Instant {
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

    /// Create a new OS window + `wgpu::Surface` + `Depth32Float` target bound to `output_id`,
    /// optionally placing the window at validated logical `outer_position`.
    #[expect(
        clippy::too_many_arguments,
        reason = "winit window creation requires event_loop, gpu, output id, title, size, optional position, and initial camera"
    )]
    pub fn open_output_at(
        &mut self,
        event_loop: &ActiveEventLoop,
        gpu: &GpuContext,
        output_id: OutputId,
        title: &str,
        logical_size: (u32, u32),
        outer_position: Option<(i32, i32)>,
        initial_camera: StageCamera,
    ) -> Result<(WinitWindowId, (f32, f32), f32, wgpu::TextureFormat), String> {
        let mut attrs = Window::default_attributes()
            .with_title(title)
            .with_inner_size(LogicalSize::new(
                f64::from(logical_size.0.max(320)),
                f64::from(logical_size.1.max(240)),
            ));
        if let Some((x, y)) = outer_position {
            attrs = attrs.with_position(LogicalPosition::new(x, y));
        }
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
        let mut traffic_lights = TrafficLightWindowState::default();
        let _ = traffic_lights.record(apply_macos_traffic_lights(
            &window,
            self.traffic_light_layout,
        ));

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
            camera: initial_camera,
            target_camera: initial_camera,
            camera_lerp_rate: self.camera_lerp_rate,
            camera_anim: self.camera_anim,
            camera_springs: CameraSpringState::rest(&initial_camera),
            pre_fit_all_distance: None,
            traffic_lights,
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
            if let Some(scale) = scale_factor {
                screen.scale_factor = (scale as f32).max(0.25);
            }
            query_window_refresh_interval(&screen.window)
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
        let _ = screen.traffic_lights.record(apply_macos_traffic_lights(
            &screen.window,
            self.traffic_light_layout,
        ));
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
        let Some(screen) = self.screens.get(&output_id) else {
            return;
        };
        let refresh = query_window_refresh_interval(&screen.window);
        if let Some(state) = self.draw_states.get_mut(&output_id) {
            state.sync.set_refresh_interval(refresh);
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

    /// Whether the active windowing backend supports programmatic OS window raising via
    /// `Window::focus_window()`. Returns `false` on Wayland (where winit's `focus_window()` is a
    /// no-op without an activation protocol), `true` on macOS, X11, and headless test doubles
    /// unless overridden in tests.
    #[must_use]
    pub fn can_raise_os_window(&self) -> bool {
        #[cfg(test)]
        if let Some(can_raise) = self.can_raise_override {
            return can_raise;
        }
        use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
        for screen in self.screens.values() {
            if let Ok(handle) = screen.window.display_handle() {
                if matches!(handle.as_raw(), RawDisplayHandle::Wayland(_)) {
                    return false;
                }
            }
        }
        true
    }

    /// Ask the OS window manager to focus/raise `output_id`'s window. Returns `false` when the
    /// platform backend cannot programmatically raise windows (e.g. Wayland) or `output_id` is
    /// not registered.
    pub fn focus_output_window(&mut self, output_id: OutputId) -> bool {
        if !self.can_raise_os_window() {
            return false;
        }
        if let Some(screen) = self.screens.get(&output_id) {
            screen.window.focus_window();
            #[cfg(test)]
            {
                *self.focus_requests.entry(output_id).or_insert(0) += 1;
            }
            return true;
        }
        #[cfg(test)]
        if self.draw_states.contains_key(&output_id) {
            *self.focus_requests.entry(output_id).or_insert(0) += 1;
            return true;
        }
        false
    }

    /// Request informational OS user attention for `output_id` (used on Wayland when a pane moves
    /// or a cross-window switch is requested without programmatic window-raise support).
    pub fn request_attention_for_output(&mut self, output_id: OutputId) -> bool {
        if let Some(screen) = self.screens.get(&output_id) {
            screen
                .window
                .request_user_attention(Some(UserAttentionType::Informational));
            #[cfg(test)]
            {
                *self.attention_requests.entry(output_id).or_insert(0) += 1;
            }
            return true;
        }
        #[cfg(test)]
        if self.draw_states.contains_key(&output_id) {
            *self.attention_requests.entry(output_id).or_insert(0) += 1;
            return true;
        }
        false
    }

    #[cfg(test)]
    pub fn set_test_can_raise_os_window(&mut self, can_raise: Option<bool>) {
        self.can_raise_override = can_raise;
    }

    #[cfg(test)]
    #[must_use]
    pub fn focus_requests(&self, output_id: OutputId) -> usize {
        self.focus_requests.get(&output_id).copied().unwrap_or(0)
    }

    #[cfg(test)]
    #[must_use]
    pub fn attention_requests(&self, output_id: OutputId) -> usize {
        self.attention_requests
            .get(&output_id)
            .copied()
            .unwrap_or(0)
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

    /// Update the desired macOS traffic-light layout and re-apply button placement across every
    /// live OS window (no-op on non-macOS windows).
    pub fn set_traffic_light_layout(&mut self, layout: TrafficLightLayout) {
        self.traffic_light_layout = layout;
        for screen in self.screens.values_mut() {
            let _ = screen
                .traffic_lights
                .record(apply_macos_traffic_lights(&screen.window, layout));
        }
    }

    /// Re-apply macOS traffic-light placement on `output_id` (e.g. after `Moved` / `Focused`
    /// transitions where AppKit may reset standard window button frames). Returns `true` when the
    /// measured `leading_inset` changed.
    pub fn reapply_traffic_lights_for_output(&mut self, output_id: OutputId) -> bool {
        let Some(screen) = self.screens.get_mut(&output_id) else {
            return false;
        };
        screen.traffic_lights.record(apply_macos_traffic_lights(
            &screen.window,
            self.traffic_light_layout,
        ))
    }

    /// Zero-cost check on `RedrawRequested`: if `output_id` was previously in macOS native
    /// fullscreen and `NSWindowStyleMask::FullScreen` has since cleared (after the final resize
    /// event), immediately re-apply `standardWindowButton:` placement and update `leading_inset`.
    pub fn reconcile_native_fullscreen_exit(&mut self, output_id: OutputId) -> bool {
        let layout = self.traffic_light_layout;
        let Some(screen) = self.screens.get_mut(&output_id) else {
            return false;
        };
        let window = &screen.window;
        screen.traffic_lights.reconcile_native_fullscreen_exit_with(
            || is_macos_native_fullscreen(window),
            || apply_macos_traffic_lights(window, layout),
        )
    }

    /// Effective horizontal clearance (logical px from window left edge) for macOS native window
    /// traffic lights on `output_id`, preferring live measured AppKit button geometry over the
    /// analytical [`TrafficLightLayout`] fallback.
    #[must_use]
    pub fn traffic_light_inset_for(&self, output_id: OutputId) -> f32 {
        self.screens
            .get(&output_id)
            .and_then(|s| s.traffic_lights.leading_inset)
            .unwrap_or(self.traffic_light_layout.leading_inset)
    }

    /// Vertical top band (logical px from window top) where macOS titlebars translate horizontally
    /// to clear native window traffic lights.
    #[must_use]
    pub const fn traffic_light_band_height(&self) -> f32 {
        self.traffic_light_layout.band_height
    }

    /// Whether `output_id`'s OS window is currently in OS-level fullscreen.
    #[must_use]
    pub fn is_os_fullscreen(&self, output_id: OutputId) -> bool {
        if let Some(screen) = self.screens.get(&output_id) {
            return screen.window.fullscreen().is_some()
                || is_macos_native_fullscreen(&screen.window).unwrap_or(false);
        }
        #[cfg(test)]
        {
            self.test_os_fullscreen
                .get(&output_id)
                .copied()
                .unwrap_or(false)
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// Enter or leave OS-level borderless fullscreen on `output_id`.
    pub fn set_os_fullscreen(&mut self, output_id: OutputId, fullscreen: bool) {
        if let Some(screen) = self.screens.get(&output_id) {
            screen
                .window
                .set_fullscreen(fullscreen.then_some(winit::window::Fullscreen::Borderless(None)));
        }
        #[cfg(test)]
        {
            self.test_os_fullscreen.insert(output_id, fullscreen);
            self.test_os_fullscreen_log.push((output_id, fullscreen));
        }
    }

    /// Enable or disable OS IME composition on `output_id` (disabled while capturing `desk://`
    /// so raw physical keys reach the remote OS without local dead-key interception).
    pub fn set_ime_allowed(&mut self, output_id: OutputId, allowed: bool) {
        if let Some(screen) = self.screens.get(&output_id) {
            screen.window.set_ime_allowed(allowed);
        }
        #[cfg(test)]
        {
            self.test_ime_allowed.insert(output_id, allowed);
        }
    }

    /// Engage or release OS relative pointer lock (`CursorGrabMode::Locked`) and cursor hiding
    /// on `output_id`. When `warp_to_center` is `true` (pointer was resting outside `output_id`'s
    /// window), warps once to the window center before locking so clicks cannot land on another
    /// app; when `false`, freezes the pointer in place without jumping. Unlocking is infallible
    /// and always restores cursor visibility.
    pub fn set_relative_pointer_lock(
        &mut self,
        output_id: OutputId,
        locked: bool,
        warp_to_center: bool,
    ) -> Result<(), String> {
        #[cfg(test)]
        if locked {
            self.test_pointer_lock_attempts += 1;
            self.test_pointer_lock_warps
                .push((output_id, warp_to_center));
            if self.test_lock_should_fail {
                return Err("test pointer lock failure".to_owned());
            }
        }
        if let Some(screen) = self.screens.get(&output_id) {
            if locked {
                // Only warp when the pointer is outside this window (otherwise a cursor hidden
                // while typing would jump to the center on the first mouse move). Never call
                // `set_cursor_position` after `Locked` is engaged.
                if warp_to_center {
                    let (w, h) = screen.logical_size;
                    let _ = screen
                        .window
                        .set_cursor_position(winit::dpi::LogicalPosition::new(
                            f64::from(w) * 0.5,
                            f64::from(h) * 0.5,
                        ));
                }
                if let Err(err) = screen
                    .window
                    .set_cursor_grab(winit::window::CursorGrabMode::Locked)
                {
                    screen.window.set_cursor_visible(true);
                    return Err(format!("{err}"));
                }
                screen.window.set_cursor_visible(false);
            } else {
                let _ = screen
                    .window
                    .set_cursor_grab(winit::window::CursorGrabMode::None);
                screen.window.set_cursor_visible(true);
            }
        }
        #[cfg(test)]
        {
            self.test_pointer_locked.insert(output_id, locked);
            self.test_pointer_lock_log.push((output_id, locked));
        }
        Ok(())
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

/// Convert an optional monitor refresh rate in millihertz into a clamped frame interval
/// (`30–360 Hz`, defaulting to [`DEFAULT_REFRESH_INTERVAL`] = 60 Hz when unavailable).
#[must_use]
pub fn frame_interval_from_millihertz(mhz: Option<u32>) -> Duration {
    match mhz.filter(|&v| v > 0) {
        Some(raw) => {
            let clamped = u64::from(raw.clamp(30_000, 360_000));
            Duration::from_nanos(1_000_000_000_000 / clamped)
        }
        None => DEFAULT_REFRESH_INTERVAL,
    }
}
