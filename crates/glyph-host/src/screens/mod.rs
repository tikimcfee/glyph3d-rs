//! Multi-output display host tracking 1..N `winit::window::Window`s, `wgpu::Surface`s,
//! and per-output `Depth32Float` textures on a single shared [`glyph_gpu::gpu::GpuContext`] and
//! [`glyph_compose::StageCompositor`].

mod camera;
mod draw_state;
mod pacing;
mod screen_set;

#[cfg(test)]
mod tests;

pub use self::camera::*;
pub use self::draw_state::*;
pub use self::screen_set::*;
pub use crate::output_sync::{
    OutputSyncMode, OutputSyncState, RedrawSchedule, SyncEffect, DEFAULT_REFRESH_INTERVAL,
};
