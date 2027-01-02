//! Platform-neutral display topology types and pluggable [`DisplayBackend`] seam.

use serde::{Deserialize, Serialize};

/// Classification of a compositor output derived from concrete compositor metadata
/// (never hardcoded connector names).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutputKind {
    Physical,
    Virtual,
}

/// Fallback predicate identifying compositor-created virtual outputs by naming convention.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "used by Linux ScreenCast physical-stream filter and KDE backend"
    )
)]
#[must_use]
pub fn is_virtual_output_name(name: &str) -> bool {
    name.starts_with("Virtual-")
}

/// Compute rounded logical dimensions `(w, h)` from physical pixel size and percentage scale
/// (`100` = `1.0x`, `150` = `1.5x`, `200` = `2.0x`).
#[must_use]
pub fn logical_size_from_physical(physical_w: u32, physical_h: u32, scale_pct: u16) -> (i32, i32) {
    let eff_pct = if scale_pct >= 25 { scale_pct } else { 100 };
    let scale = f64::from(eff_pct) / 100.0;
    let w = (f64::from(physical_w) / scale)
        .round()
        .clamp(1.0, f64::from(i32::MAX)) as i32;
    let h = (f64::from(physical_h) / scale)
        .round()
        .clamp(1.0, f64::from(i32::MAX)) as i32;
    (w, h)
}

/// Snapshot of one output reported by a compositor backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositorOutput {
    pub name: String,
    pub kind: OutputKind,
    pub connected: bool,
    pub enabled: bool,
    pub pos: (i32, i32),
    pub physical_size: (u32, u32),
    pub scale_pct: u16,
    pub can_disable: bool,
}

impl CompositorOutput {
    /// Logical desktop dimensions derived from `physical_size` and `scale_pct`.
    #[must_use]
    pub fn logical_size(&self) -> (i32, i32) {
        logical_size_from_physical(self.physical_size.0, self.physical_size.1, self.scale_pct)
    }
}

/// 1-indexed virtual display slot identifier (`1, 2, 3, ...`), allocating the lowest unused
/// positive slot so viewer titles read `"{host} virtual 1"`, `"{host} virtual 2"`, etc.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct VirtualSlotId(pub u32);

/// Row-major 2D grid position for a virtual display slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GridCoord {
    pub row: u32,
    pub col: u32,
}

/// Desired state of one active daemon-owned virtual display slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualSlotSpec {
    pub slot: VirtualSlotId,
    pub coord: GridCoord,
    pub mapping_id: String,
    pub physical_w: u32,
    pub physical_h: u32,
    pub scale_pct: u16,
}

impl VirtualSlotSpec {
    /// Target logical dimensions derived from `(physical_w, physical_h)` and `scale_pct`.
    #[must_use]
    pub fn logical_size(&self) -> (i32, i32) {
        logical_size_from_physical(self.physical_w, self.physical_h, self.scale_pct)
    }
}

/// Minimal-diff mutation for one compositor output.
///
/// Only fields that actually differ from the live compositor state are `Some(...)`; patches with
/// all three fields `None` are never emitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputPatch {
    pub name: String,
    pub enable: Option<bool>,
    pub pos: Option<(i32, i32)>,
    pub scale_pct: Option<u16>,
}

impl OutputPatch {
    /// Returns `true` if no fields require mutation.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.enable.is_none() && self.pos.is_none() && self.scale_pct.is_none()
    }
}

/// Pluggable compositor output backend (minimal-diff KDE in Stage 1; native Wayland, GNOME,
/// wlroots, or macOS backends behind the same trait later).
pub trait DisplayBackend: Send + Sync {
    /// Snapshot every output currently known to the compositor.
    ///
    /// # Errors
    /// Returns an error if the compositor cannot be queried.
    fn snapshot(&self) -> Result<Vec<CompositorOutput>, String>;

    /// Atomically apply minimal-diff output patches.
    ///
    /// # Errors
    /// Returns an error if the compositor rejects or fails to apply the patches.
    fn apply(&self, patches: &[OutputPatch]) -> Result<(), String>;

    /// Whether a supported compositor backend is currently available on this host.
    fn is_available(&self) -> bool;
}

/// No-op [`DisplayBackend`] for hosts without a supported compositor backend (headless/non-KDE/macOS).
#[cfg_attr(
    all(target_os = "linux", not(test)),
    expect(
        dead_code,
        reason = "fallback DisplayBackend used on non-Linux hosts and tests"
    )
)]
pub struct NoopDisplayBackend;

impl DisplayBackend for NoopDisplayBackend {
    fn snapshot(&self) -> Result<Vec<CompositorOutput>, String> {
        Ok(Vec::new())
    }

    fn apply(&self, _patches: &[OutputPatch]) -> Result<(), String> {
        Ok(())
    }

    fn is_available(&self) -> bool {
        false
    }
}
