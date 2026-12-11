//! Strongly typed identifiers for the 3D window manager core.

use serde::{Deserialize, Serialize};

/// Unique identifier for a display output (physical monitor or host window target).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct OutputId(pub u64);

/// Unique identifier for a workspace belonging to an output.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct WorkspaceId(pub u64);

/// Unique identifier for a managed window slab in 3D space.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct WindowId(pub u64);

/// Unique identifier for an underlying surface attached through `glyph-port`.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct SurfaceId(pub u64);

/// Unique identifier for a screen-space or world-space layer surface (HUD/bar/overlay).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct LayerSurfaceId(pub u64);

/// Monotonic configure transaction serial shared across `Configure` and `Commit`.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ConfigureSerial(pub u64);

impl ConfigureSerial {
    /// Return the next monotonic serial.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}
