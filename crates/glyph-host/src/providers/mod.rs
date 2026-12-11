//! Surface providers bridging external content sources into `glyph-port`.

pub mod repo_scene;
pub mod terminal;

pub use repo_scene::{Scene3DProvider, DEFAULT_SCENE_DEPTH};
pub use terminal::{TerminalHub, TerminalProvider, DEFAULT_CELL_SIZE};

use glyph_compose::StageCompositor;
use glyph_gpu::gpu::GpuContext;
use glyph_port::SurfaceProvider;

/// Concrete host provider slot managed by [`crate::app::StageApp`].
pub enum HostProvider {
    Terminal(Box<TerminalProvider>),
    Scene3D(Box<Scene3DProvider>),
}

impl HostProvider {
    #[must_use]
    pub fn as_provider(&self) -> &dyn SurfaceProvider {
        match self {
            Self::Terminal(t) => t.as_ref(),
            Self::Scene3D(s) => s.as_ref(),
        }
    }

    pub fn as_provider_mut(&mut self) -> &mut dyn SurfaceProvider {
        match self {
            Self::Terminal(t) => t.as_mut(),
            Self::Scene3D(s) => s.as_mut(),
        }
    }

    /// Render any offscreen GPU scene targets and register updated views with `compositor`.
    /// Returns `true` if a new offscreen frame was rendered.
    pub fn render_offscreen(
        &mut self,
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        elapsed_secs: f32,
    ) -> bool {
        match self {
            Self::Terminal(_) => false,
            Self::Scene3D(s) => s.render_if_needed(gpu, compositor, elapsed_secs),
        }
    }

    /// Unregister any GPU texture owned by this provider from `compositor`.
    pub fn unregister_gpu(&mut self, compositor: &mut StageCompositor) {
        if let Self::Scene3D(s) = self {
            s.unregister_texture(compositor);
        }
    }

    /// Cell metrics if this provider is a terminal grid surface.
    #[must_use]
    pub fn cell_size(&self) -> Option<(f32, f32)> {
        match self {
            Self::Terminal(t) => Some(t.cell_size()),
            Self::Scene3D(_) => None,
        }
    }

    /// Whether this provider is actively animating and requires another frame tick.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        match self {
            Self::Terminal(_) => false,
            Self::Scene3D(s) => s.is_animating(),
        }
    }

    /// Update the display DPI scale factor for offscreen GPU render targets.
    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        if let Self::Scene3D(s) = self {
            s.set_scale_factor(scale_factor);
        }
    }
}
