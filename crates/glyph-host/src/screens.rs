//! Multi-output display host tracking 1..N `winit::window::Window`s, `wgpu::Surface`s,
//! and per-output `Depth32Float` textures on a single shared [`GpuContext`] and
//! [`glyph_compose::StageCompositor`].

use std::collections::HashMap;
use std::sync::Arc;

use glam::Vec3;
use glyph_compose::{StageCamera, STAGE_DEPTH_FORMAT};
use glyph_gpu::gpu::GpuContext;
use glyph_wm::OutputId;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowId as WinitWindowId};

/// Smooth exponential camera convergence rate (1/seconds).
const CAMERA_LERP_RATE: f32 = 14.0;
const CAMERA_EPS: f32 = 1e-3;

/// Per-output swapchain, depth target, and camera state owned by [`ScreenSet`].
pub struct OutputScreen {
    pub output_id: OutputId,
    pub window: Arc<Window>,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub depth_view: wgpu::TextureView,
    pub scale_factor: f32,
    pub logical_size: (f32, f32),
    pub camera: StageCamera,
    pub target_camera: StageCamera,
    pub needs_redraw: bool,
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
        self.needs_redraw = true;
    }

    /// Advance `camera` smoothly toward `target_camera`; returns `true` if the camera moved.
    pub fn step_camera(&mut self, dt_secs: f32) -> bool {
        let moved = smooth_step_camera(&mut self.camera, &self.target_camera, dt_secs);
        if moved {
            self.needs_redraw = true;
        }
        moved
    }

    /// Snap `camera` immediately to `target_camera`.
    pub fn snap_camera(&mut self) {
        self.camera = self.target_camera;
        self.needs_redraw = true;
    }

    /// Reset orbit/zoom parameters back to clean defaults for the current logical viewport.
    pub fn reset_camera(&mut self) {
        let proj = self.target_camera.projection;
        let mut reset = default_camera_for_viewport(self.logical_size);
        reset.projection = proj;
        self.target_camera = reset;
        self.needs_redraw = true;
    }
}

/// Manages 1..N OS windows / `wgpu::Surface`s mapped bidirectionally to [`OutputId`]s.
pub struct ScreenSet {
    screens: HashMap<OutputId, OutputScreen>,
    by_window: HashMap<WinitWindowId, OutputId>,
    preferred_format: Option<wgpu::TextureFormat>,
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
            by_window: HashMap::new(),
            preferred_format: None,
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

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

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
            output_id,
            window,
            surface,
            config,
            depth_view,
            scale_factor,
            logical_size: actual_logical,
            camera: initial_camera,
            target_camera: initial_camera,
            needs_redraw: true,
        };

        self.by_window.insert(win_id, output_id);
        self.screens.insert(output_id, screen);

        Ok((win_id, actual_logical, scale_factor, format))
    }

    /// Resize one output's swapchain and depth buffer; ignores zero-sized minimized events.
    pub fn resize(
        &mut self,
        gpu: &GpuContext,
        window_id: WinitWindowId,
        new_size: PhysicalSize<u32>,
    ) -> Option<(OutputId, (f32, f32), f32)> {
        if new_size.width == 0 || new_size.height == 0 {
            return None;
        }
        let output_id = *self.by_window.get(&window_id)?;
        let screen = self.screens.get_mut(&output_id)?;
        screen.reconfigure(gpu, new_size.width, new_size.height);
        Some((output_id, screen.logical_size, screen.scale_factor))
    }

    /// Update scale factor (e.g. moving a window across monitors with different DPI).
    pub fn update_scale_factor(
        &mut self,
        gpu: &GpuContext,
        window_id: WinitWindowId,
        scale_factor: f64,
        new_size: PhysicalSize<u32>,
    ) -> Option<(OutputId, (f32, f32), f32)> {
        let output_id = *self.by_window.get(&window_id)?;
        let screen = self.screens.get_mut(&output_id)?;
        screen.scale_factor = (scale_factor as f32).max(0.25);
        if new_size.width == 0 || new_size.height == 0 {
            return None;
        }
        screen.reconfigure(gpu, new_size.width, new_size.height);
        Some((output_id, screen.logical_size, screen.scale_factor))
    }

    /// Remove and drop an OS window + surface, returning its [`OutputId`].
    pub fn close_window(&mut self, window_id: WinitWindowId) -> Option<OutputId> {
        let output_id = self.by_window.remove(&window_id)?;
        self.screens.remove(&output_id);
        Some(output_id)
    }

    /// Drop every OS window and GPU swapchain surface (called during `ApplicationHandler::exiting`
    /// before winit tears down the display connection).
    pub fn clear(&mut self) {
        self.by_window.clear();
        self.screens.clear();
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

    pub fn get_by_window_mut(&mut self, window_id: WinitWindowId) -> Option<&mut OutputScreen> {
        let id = self.output_for_window(window_id)?;
        self.screens.get_mut(&id)
    }

    pub fn output_ids(&self) -> Vec<OutputId> {
        self.screens.keys().copied().collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&OutputId, &OutputScreen)> {
        self.screens.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&OutputId, &mut OutputScreen)> {
        self.screens.iter_mut()
    }

    pub fn mark_redraw(&mut self, output_id: OutputId) {
        if let Some(screen) = self.screens.get_mut(&output_id) {
            screen.needs_redraw = true;
            screen.window.request_redraw();
        }
    }

    pub fn mark_redraw_all(&mut self) {
        for screen in self.screens.values_mut() {
            screen.needs_redraw = true;
            screen.window.request_redraw();
        }
    }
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

/// Exponentially interpolate `cur` toward `target` over `dt_secs`; returns `true` while moving.
pub fn smooth_step_camera(cur: &mut StageCamera, target: &StageCamera, dt_secs: f32) -> bool {
    let mut changed = false;
    if cur.projection != target.projection {
        cur.projection = target.projection;
        changed = true;
    }
    let dt = dt_secs.clamp(0.0, 0.1);
    let alpha = 1.0 - (-CAMERA_LERP_RATE * dt).exp();

    let lerp_f32 = |a: &mut f32, b: f32, flag: &mut bool| {
        let diff = b - *a;
        if diff.abs() <= CAMERA_EPS {
            if diff != 0.0 {
                *a = b;
                *flag = true;
            }
        } else {
            *a += diff * alpha;
            *flag = true;
        }
    };

    lerp_f32(&mut cur.target.x, target.target.x, &mut changed);
    lerp_f32(&mut cur.target.y, target.target.y, &mut changed);
    lerp_f32(&mut cur.target.z, target.target.z, &mut changed);
    lerp_f32(&mut cur.zoom, target.zoom, &mut changed);
    lerp_f32(&mut cur.yaw, target.yaw, &mut changed);
    lerp_f32(&mut cur.pitch, target.pitch, &mut changed);
    lerp_f32(&mut cur.distance, target.distance, &mut changed);
    lerp_f32(&mut cur.fov_y, target.fov_y, &mut changed);
    changed
}

#[cfg(test)]
mod tests {
    use glyph_wm::CameraProjection;

    use super::*;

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
}
