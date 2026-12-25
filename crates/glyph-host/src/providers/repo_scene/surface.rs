//! Viewport scaling, offscreen frame rendering, and [`SurfaceProvider`] protocol handling for
//! [`Scene3DProvider`].

use glyph_compose::StageCompositor;
use glyph_engine::scene::FrameTarget;
use glyph_gpu::gpu::GpuContext;
use glyph_port::{
    CompositorMessage, ExternalTextureDesc, SurfaceMessage, SurfaceMeta, SurfaceProvider,
};
use glyph_wm::SurfaceId;

use super::provider::Scene3DProvider;
use super::runtime::{OffscreenTarget, MAX_SCENE_PX, MIN_SCENE_PX, SCENE_COLOR_FORMAT};

/// Desired vs rendered pixel dimensions and DPI scale factor for a [`Scene3DProvider`].
pub(super) struct SceneViewportState {
    pub(super) desired_px: (u32, u32),
    pub(super) rendered_px: (u32, u32),
    pub(super) last_configure_logical: Option<(f32, f32)>,
    pub(super) scale_factor: f32,
}

impl SceneViewportState {
    pub(super) fn new(initial_px: (u32, u32)) -> Self {
        Self {
            desired_px: initial_px,
            rendered_px: initial_px,
            last_configure_logical: None,
            scale_factor: 1.0,
        }
    }

    fn scaled_px(logical_w: f32, logical_h: f32, scale_factor: f32) -> (u32, u32) {
        let w = ((logical_w * scale_factor).round() as u32).clamp(MIN_SCENE_PX, MAX_SCENE_PX);
        let h = ((logical_h * scale_factor).round() as u32).clamp(MIN_SCENE_PX, MAX_SCENE_PX);
        (w, h)
    }

    /// Apply a display scale factor change, returning `true` if `desired_px` changed.
    fn set_scale_factor(&mut self, scale_factor: f32) -> bool {
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return false;
        }
        let clamped = scale_factor.max(0.25);
        if (clamped - self.scale_factor).abs() < 1e-4 {
            return false;
        }
        self.scale_factor = clamped;
        if let Some((lw, lh)) = self.last_configure_logical {
            let next = Self::scaled_px(lw, lh, self.scale_factor);
            if next != self.desired_px {
                self.desired_px = next;
                return true;
            }
        }
        false
    }

    /// Record a compositor `Configure` size, returning `true` if `desired_px` changed.
    fn configure(&mut self, logical_w: f32, logical_h: f32) -> bool {
        self.last_configure_logical = Some((logical_w, logical_h));
        let next = Self::scaled_px(logical_w, logical_h, self.scale_factor);
        if next != self.desired_px {
            self.desired_px = next;
            true
        } else {
            false
        }
    }

    fn logical_size(&self) -> (f32, f32) {
        let denom = self.scale_factor.max(0.25);
        (
            self.desired_px.0 as f32 / denom,
            self.desired_px.1 as f32 / denom,
        )
    }

    pub(super) fn clamped_target_px(&self, max_texture_dim: u32) -> (u32, u32) {
        let max_dim = max_texture_dim.min(MAX_SCENE_PX);
        (
            self.desired_px.0.clamp(MIN_SCENE_PX, max_dim),
            self.desired_px.1.clamp(MIN_SCENE_PX, max_dim),
        )
    }
}

impl Scene3DProvider {
    /// Update this scene's display DPI scale factor, rescaling the desired offscreen target
    /// resolution when a logical configure size is already known. Idempotent when unchanged.
    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        if self.viewport.set_scale_factor(scale_factor) && self.runtime.get().ready.is_some() {
            self.dirty = true;
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn scale_factor(&self) -> f32 {
        self.viewport.scale_factor
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn desired_px(&self) -> (u32, u32) {
        self.viewport.desired_px
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.visible
            && self.runtime.get().ready.is_some()
            && (self.dirty || self.input.has_held_fly_keys())
    }

    /// Resize the offscreen render target if `Configure` changed dimensions, render `GlyphScene`
    /// into it when dirty or animating, and keep `StageCompositor`'s texture view up to date.
    pub fn render_if_needed(
        &mut self,
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        elapsed_secs: f32,
    ) -> bool {
        if !self.visible {
            return false;
        }
        if self.runtime.get().ready.is_none() {
            return false;
        }
        let needs_resize = self.viewport.rendered_px != self.viewport.desired_px;
        if !self.dirty && !needs_resize && !self.input.has_held_fly_keys() {
            return false;
        }

        let (w, h) = self
            .viewport
            .clamped_target_px(gpu.device.limits().max_texture_dimension_2d);
        let rt = self.runtime.get_mut();
        let Some(ready) = rt.ready.as_mut() else {
            return false;
        };

        if needs_resize || ready.target.is_none() {
            let new_target = OffscreenTarget::new(gpu, w, h);
            compositor.register_texture(self.texture_id, new_target.compositor_view());
            self.texture_registered = true;
            ready
                .scene
                .set_viewport(new_target.width, new_target.height);
            self.viewport.rendered_px = (new_target.width, new_target.height);
            ready.target = Some(new_target);
        }

        let (Some(renderer), Some(target)) = (ready.renderer.as_mut(), ready.target.as_ref())
        else {
            self.dirty = false;
            return false;
        };

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("glyph-host-scene3d-render"),
            });
        let frame_target = FrameTarget {
            color_view: &target.color_view,
            color_texture: &target.color_texture,
            color_format: SCENE_COLOR_FORMAT,
            depth_view: &target.depth_view,
            width: target.width,
            height: target.height,
        };
        renderer.render(
            gpu,
            &mut encoder,
            &frame_target,
            &*ready.scene,
            elapsed_secs,
        );
        gpu.queue.submit(std::iter::once(encoder.finish()));

        self.dirty = false;
        self.content_gen += 1;
        true
    }

    /// Remove this surface's offscreen texture view from `compositor`.
    pub fn unregister_texture(&mut self, compositor: &mut StageCompositor) {
        if self.texture_registered {
            compositor.unregister_texture(self.texture_id);
            self.texture_registered = false;
        }
    }

    pub(super) fn release_all_fly_keys(&mut self) {
        let scene = self
            .runtime
            .get_mut()
            .ready
            .as_mut()
            .map(|ready| &mut *ready.scene);
        self.input.release_all_fly_keys(scene);
    }
}

impl SurfaceProvider for Scene3DProvider {
    fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    fn meta(&self) -> &SurfaceMeta {
        &self.meta
    }

    fn poll(&mut self, dt_secs: f32) -> Vec<SurfaceMessage> {
        let mut out = Vec::new();
        if !self.registered_emitted {
            self.registered_emitted = true;
            out.push(SurfaceMessage::Register {
                surface: self.surface_id,
                meta: self.meta.clone(),
            });
        }

        if self.visible {
            let dt = dt_secs.clamp(0.0, 0.1);
            if dt > 0.0 {
                if let Some(ready) = self.runtime.get_mut().ready.as_mut() {
                    ready.scene.tick(dt);
                    ready.scene.animate(dt);
                    if self.input.has_held_fly_keys() {
                        self.dirty = true;
                    }
                }
            }
        }

        if self.pending_ack.is_some() || (self.visible && self.dirty) {
            self.commit_serial += 1;
            out.push(SurfaceMessage::Commit {
                surface: self.surface_id,
                serial: self.commit_serial,
                ack_configure: self.pending_ack.take(),
                committed_size: self.viewport.logical_size(),
                content_gen: self.content_gen,
            });
        }

        out
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        match msg {
            CompositorMessage::Configure { configure, .. } => {
                self.pending_ack = Some(configure.serial);
                if self.viewport.configure(configure.width, configure.height)
                    && self.runtime.get().ready.is_some()
                {
                    self.dirty = true;
                }
            }
            CompositorMessage::Visibility { visible, .. } => {
                if visible == self.visible {
                    return;
                }
                self.visible = visible;
                if visible {
                    if self.runtime.get().ready.is_some() {
                        self.dirty = true;
                    }
                } else {
                    self.release_all_fly_keys();
                }
            }
            CompositorMessage::Focus { focused, .. } => {
                self.focused = focused;
                if !focused {
                    self.release_all_fly_keys();
                }
            }
            CompositorMessage::Input { event, .. } => {
                let scale = self.viewport.scale_factor;
                let scene = self
                    .runtime
                    .get_mut()
                    .ready
                    .as_mut()
                    .map(|ready| &mut *ready.scene);
                if self.input.handle_input(event, scale, scene) {
                    self.dirty = true;
                }
            }
            CompositorMessage::CloseRequested { .. } => {
                self.cancel_pending_load();
                self.release_all_fly_keys();
            }
        }
    }

    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        if !self.texture_registered {
            return None;
        }
        Some(ExternalTextureDesc {
            texture_id: self.texture_id,
            width: self.viewport.rendered_px.0,
            height: self.viewport.rendered_px.1,
            expect_px: self.viewport.desired_px,
            premultiplied: false,
        })
    }

    fn set_scale_factor(&mut self, scale: f32) {
        Scene3DProvider::set_scale_factor(self, scale);
    }
}
