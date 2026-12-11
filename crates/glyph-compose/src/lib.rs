//! `glyph-compose` — multi-output, 3D-by-default `wgpu` compositor.

pub mod camera;
pub mod frame;
#[cfg(feature = "wgpu")]
pub mod renderer;

pub use camera::{StageCamera, DEFAULT_Z_MAX, DEFAULT_Z_MIN};
pub use frame::{ComposeFrame, HudLayerDraw, WindowContent, WindowDraw};
#[cfg(feature = "wgpu")]
pub use renderer::{StageCompositor, StageTarget, STAGE_DEPTH_FORMAT};
