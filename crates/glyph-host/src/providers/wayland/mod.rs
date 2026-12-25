//! Nested Linux Wayland surfaces: [`WaylandManager`] runs `glyph_wayland::WaylandHost`
//! and routes its events; each toplevel is a [`WaylandSurfaceProvider`] that turns committed
//! `wl_shm` buffers into [`PixelFrame`]s and DMA-BUFs into zero-copy [`GpuSurfaceHandle`]s, its
//! popups and subsurfaces into [`SurfaceOverlay`]s, and compositor messages into
//! [`WaylandCommand`]s.
//!
//! Each frame's `wp_viewport` state (logical size, source crop) and the toplevel's CSD window
//! geometry decide how its texture maps onto the window: [`WaylandSurfaceProvider`] reports the
//! texel crop through [`SurfaceProvider::texture_src_rect`] and `expect_px` at the texture's scale
//! through [`SurfaceProvider::external_texture`] (so a 2x HiDPI buffer fills its window), and gives
//! each overlay its logical size and crop. Pointer input goes to the topmost surface whose input
//! region holds the point: popups (and their subsurfaces), then the toplevel's subsurfaces above
//! it, the toplevel, and those below it ([`region_contains`]).
//!
//! Providers never hold the server handle: commands collect in an outbox that the app
//! flushes through [`WaylandManager::send`] once per event-loop turn (and before a closed
//! provider is dropped), so the provider stays a plain, testable value.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glyph_compose::SurfaceOverlay;
use glyph_port::{
    CompositorMessage, ContentKind, ExternalTextureDesc, GpuSurfaceHandle, MouseButton,
    PixelFormat, PixelFrame, SurfaceInput, SurfaceMessage, SurfaceMeta, SurfaceProvider,
};
#[cfg(target_os = "linux")]
use glyph_wayland::DmabufFrame;
use glyph_wayland::{
    ClientId, DmabufConfig, InputRegionOp, ShmFormat, ShmFrame, SurfaceKey, ToplevelAction,
    WaylandCommand, WaylandConfig, WaylandEvent, WaylandHost,
};
use glyph_wm::{Rect2D, SizeConstraints, SurfaceId, WindowConfigure};

use super::pixels::{validate_frame, AckMode, PixelSurface, SurfaceLifecycle};

mod codes;
mod frames;
mod input;
mod manager;
mod popups;
mod provider;
mod surface_types;

#[cfg(test)]
mod m3_tests;
#[cfg(test)]
mod m4_tests;
#[cfg(test)]
mod tests;

pub use codes::*;
pub use frames::*;
pub use manager::*;
pub use provider::WaylandSurfaceProvider;
pub use surface_types::{ChildContent, ChildSurfaceUpload, SubsurfaceStack};
use surface_types::{ChildSurface, ChildView, ContentView, FrameMeta, PopupState};
