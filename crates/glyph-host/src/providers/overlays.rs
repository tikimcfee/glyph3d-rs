//! Shared child-overlay state ([`OverlaySet`]) for out-of-process `ExternalRingProvider`
//! (`SurfacePort` GPU overlays) and `RemoteStreamProvider` (`remote` v2 multi-layer batches).
//!
//! Keeps placement metadata, lazy compositor texture IDs, stale-texture cleanup, GPU fence
//! retirement for `IOSurface` overlays, and per-overlay `PixelBatch` surface state in one owner
//! so both providers plug identically into `StageCompositor` (`SurfaceOverlay`), `PointerRouter`
//! (`PopupHitRegion`), and `StageApp::dismiss_grabbing_popups_except`.

use std::collections::HashMap;

use glyph_compose::SurfaceOverlay;
use glyph_port::{
    ColorSpace, GpuSurfaceHandle, OverlayPlacement, PixelBatch, PixelFormat, MAX_OVERLAYS_PER_PANE,
};
use glyph_wm::Rect2D;

/// `(iosurface_id, serial)` pair identifying an overlay GPU surface to release.
pub(crate) type OverlayGpuRelease = (u32, u64);

/// Validated backing surface state of one remote multi-layer overlay (`layer != 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OverlayBatchState {
    pub surface_gen: u32,
    pub width: u32,
    pub height: u32,
    pub scale_fp8: u16,
    pub format: PixelFormat,
    pub color_space: ColorSpace,
    pub premultiplied: bool,
}

impl OverlayBatchState {
    #[must_use]
    pub(crate) fn from_batch(batch: &PixelBatch) -> Self {
        Self {
            surface_gen: batch.surface_gen,
            width: batch.width,
            height: batch.height,
            scale_fp8: batch.scale_fp8,
            format: batch.format,
            color_space: batch.color_space,
            premultiplied: batch.premultiplied,
        }
    }
}

/// Pending zero-copy GPU overlay upload handed from [`OverlaySet::take_gpu_uploads`] into
/// `HostProvider::sync_child_surfaces_with_errors`.
pub(crate) struct OverlayGpuUpload {
    pub overlay_id: u32,
    pub texture_id: u64,
    pub handle: GpuSurfaceHandle,
}

#[derive(Clone, Copy, Debug)]
struct PresentedOverlay {
    size_px: (u32, u32),
    premultiplied: bool,
    src_rect: Option<[f32; 4]>,
}

struct OverlayEntry {
    placement: OverlayPlacement,
    texture_id: Option<u64>,
    presented: Option<PresentedOverlay>,
    // GPU-overlay lifecycle (ExternalRingProvider):
    pending_gpu: Option<(GpuSurfaceHandle, u64, Option<[u32; 4]>)>,
    gpu_in_flight: Option<(Option<u32>, u64, Option<[u32; 4]>)>,
    gpu_displayed: Option<(u32, u64)>,
    // Remote batch lifecycle (RemoteStreamProvider):
    batch_state: Option<OverlayBatchState>,
    awaiting_full: bool,
}

impl OverlayEntry {
    fn new(placement: OverlayPlacement) -> Self {
        Self {
            placement,
            texture_id: None,
            presented: None,
            pending_gpu: None,
            gpu_in_flight: None,
            gpu_displayed: None,
            batch_state: None,
            awaiting_full: false,
        }
    }
}

fn gpu_iosurface_id(handle: &GpuSurfaceHandle) -> Option<u32> {
    match handle {
        GpuSurfaceHandle::IoSurface { iosurface_id, .. } => Some(*iosurface_id),
        #[cfg(target_os = "linux")]
        GpuSurfaceHandle::DmaBuf { .. } => None,
    }
}

fn gpu_releases(entry: &mut OverlayEntry) -> (Vec<OverlayGpuRelease>, Option<OverlayGpuRelease>) {
    let mut immediate = Vec::new();
    if let Some((handle, serial, _)) = entry.pending_gpu.take() {
        if let Some(ios) = gpu_iosurface_id(&handle) {
            immediate.push((ios, serial));
        }
    }
    if let Some((Some(ios), serial, _)) = entry.gpu_in_flight.take() {
        immediate.push((ios, serial));
    }
    let retired = entry.gpu_displayed.take();
    (immediate, retired)
}

/// Per-pane collection of child overlays shared by [`super::ExternalRingProvider`] and
/// [`super::RemoteStreamProvider`].
#[derive(Default)]
pub(crate) struct OverlaySet {
    entries: HashMap<u32, OverlayEntry>,
    stale_textures: Vec<u64>,
}

impl OverlaySet {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) fn contains(&self, id: u32) -> bool {
        self.entries.contains_key(&id)
    }

    /// Insert or update placement for overlay `placement.id`. Returns `true` when placement
    /// changed or a new entry was created (`false` when ignored due to cap or unchanged).
    pub(crate) fn upsert(&mut self, placement: OverlayPlacement) -> bool {
        if placement.id == 0 {
            return false;
        }
        if let Some(entry) = self.entries.get_mut(&placement.id) {
            if entry.placement == placement {
                return false;
            }
            entry.placement = placement;
            return true;
        }
        if self.entries.len() >= MAX_OVERLAYS_PER_PANE {
            return false;
        }
        self.entries
            .insert(placement.id, OverlayEntry::new(placement));
        true
    }

    /// Remove overlay `id`, queuing its compositor texture for unregistration.
    ///
    /// Returns `(existed, immediate_gpu_releases, retired_displayed_gpu)` so callers can emit
    /// immediate `GpuFrameReleased` for never-sampled surfaces and retire displayed surfaces
    /// through `GpuFenceRetirer`.
    pub(crate) fn remove(
        &mut self,
        id: u32,
    ) -> (bool, Vec<OverlayGpuRelease>, Option<OverlayGpuRelease>) {
        let Some(mut entry) = self.entries.remove(&id) else {
            return (false, Vec::new(), None);
        };
        if let Some(tex) = entry.texture_id {
            self.stale_textures.push(tex);
        }
        let (immediate, retired) = gpu_releases(&mut entry);
        (true, immediate, retired)
    }

    /// Queue a pending zero-copy GPU frame for overlay `id`.
    ///
    /// Returns `Some((iosurface_id, serial))` to release immediately when `id` is unknown or a
    /// previous untaken GPU frame for `id` was superseded.
    pub(crate) fn push_gpu_frame(
        &mut self,
        id: u32,
        handle: GpuSurfaceHandle,
        serial: u64,
        src_crop: Option<[u32; 4]>,
    ) -> Option<(u32, u64)> {
        let Some(entry) = self.entries.get_mut(&id) else {
            return gpu_iosurface_id(&handle).map(|ios| (ios, serial));
        };
        entry
            .pending_gpu
            .replace((handle, serial, src_crop))
            .and_then(|(old, old_serial, _)| gpu_iosurface_id(&old).map(|ios| (ios, old_serial)))
    }

    /// Take all pending GPU overlay uploads, lazily allocating texture IDs via `alloc_tex_id`.
    /// Also returns any previously in-flight untaken GPU surfaces to release immediately.
    pub(crate) fn take_gpu_uploads(
        &mut self,
        alloc_tex_id: &mut dyn FnMut() -> u64,
    ) -> (Vec<OverlayGpuUpload>, Vec<(u32, u64)>) {
        let mut uploads = Vec::new();
        let mut immediate_releases = Vec::new();
        let mut ids: Vec<u32> = self.entries.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            let Some((handle, serial, src_crop)) = entry.pending_gpu.take() else {
                continue;
            };
            let tex_id = *entry.texture_id.get_or_insert_with(&mut *alloc_tex_id);
            let ios = gpu_iosurface_id(&handle);
            if let Some((Some(prev_ios), prev_serial, _)) =
                entry.gpu_in_flight.replace((ios, serial, src_crop))
            {
                immediate_releases.push((prev_ios, prev_serial));
            }
            uploads.push(OverlayGpuUpload {
                overlay_id: id,
                texture_id: tex_id,
                handle,
            });
        }
        (uploads, immediate_releases)
    }

    /// Record that the in-flight GPU handle for overlay `id` was imported and now backs its
    /// texture. Returns any previously displayed `(iosurface_id, serial)` to retire via GPU fence.
    pub(crate) fn mark_gpu_presented(
        &mut self,
        id: u32,
        width: u32,
        height: u32,
        premultiplied: bool,
    ) -> Option<(u32, u64)> {
        let entry = self.entries.get_mut(&id)?;
        let (ios, serial, src_crop) = entry.gpu_in_flight.take()?;
        let retired = entry.gpu_displayed.take();
        if let Some(ios_id) = ios {
            entry.gpu_displayed = Some((ios_id, serial));
        }
        entry.presented = Some(PresentedOverlay {
            size_px: (width, height),
            premultiplied,
            src_rect: src_crop.map(|c| c.map(|v| v as f32)),
        });
        retired
    }

    /// Record that importing the in-flight GPU handle for overlay `id` failed, returning its
    /// `(iosurface_id, serial)` for immediate release.
    pub(crate) fn mark_gpu_import_failed(&mut self, id: u32) -> Option<(u32, u64)> {
        let entry = self.entries.get_mut(&id)?;
        let (ios, serial, _) = entry.gpu_in_flight.take()?;
        ios.map(|ios_id| (ios_id, serial))
    }

    /// Return (or lazily allocate) the compositor texture ID for registered overlay `id`.
    pub(crate) fn texture_id_or_alloc(
        &mut self,
        id: u32,
        alloc_tex_id: &mut dyn FnMut() -> u64,
    ) -> Option<u64> {
        let entry = self.entries.get_mut(&id)?;
        Some(*entry.texture_id.get_or_insert_with(alloc_tex_id))
    }

    #[must_use]
    pub(crate) fn batch_state(&self, id: u32) -> Option<OverlayBatchState> {
        self.entries.get(&id).and_then(|e| e.batch_state)
    }

    #[must_use]
    pub(crate) fn is_awaiting_full(&self, id: u32) -> bool {
        self.entries.get(&id).is_some_and(|e| e.awaiting_full)
    }

    pub(crate) fn set_awaiting_full(&mut self, id: u32, awaiting: bool) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.awaiting_full = awaiting;
        }
    }

    pub(crate) fn mark_batch_presented(&mut self, id: u32, state: OverlayBatchState) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.batch_state = Some(state);
            entry.awaiting_full = false;
            entry.presented = Some(PresentedOverlay {
                size_px: (state.width, state.height),
                premultiplied: state.premultiplied,
                src_rect: None,
            });
        }
    }

    /// Build [`SurfaceOverlay`] descriptors for all presented overlays, sorted bottom-to-top by
    /// `(z, id)`.
    #[must_use]
    pub(crate) fn overlays(&self) -> Vec<SurfaceOverlay> {
        let mut sorted: Vec<&OverlayEntry> = self
            .entries
            .values()
            .filter(|e| e.texture_id.is_some() && e.presented.is_some())
            .collect();
        sorted.sort_by_key(|e| (e.placement.z, e.placement.id));
        sorted
            .into_iter()
            .filter_map(|e| {
                let texture_id = e.texture_id?;
                let p = e.presented?;
                Some(SurfaceOverlay {
                    texture_id,
                    offset: (e.placement.rect[0] as f32, e.placement.rect[1] as f32),
                    size: (e.placement.rect[2] as f32, e.placement.rect[3] as f32),
                    size_px: p.size_px,
                    src_rect: p.src_rect,
                    premultiplied: p.premultiplied,
                    clipped_to_parent: e.placement.clipped,
                    z_order: e.placement.z,
                })
            })
            .collect()
    }

    /// Content-local rectangles of presented foreground unclipped overlays (`!clipped && z >= 0`),
    /// ordered bottom-to-top so [`crate::input::PointerRouter`] hit-tests overhanging popups
    /// topmost-first without letting invisible or behind-pane overlays steal pointer hits.
    #[must_use]
    pub(crate) fn popup_overlay_rects(&self) -> Vec<Rect2D> {
        let mut sorted: Vec<&OverlayEntry> = self
            .entries
            .values()
            .filter(|e| e.presented.is_some() && !e.placement.clipped && e.placement.z >= 0)
            .collect();
        sorted.sort_by_key(|e| (e.placement.z, e.placement.id));
        sorted
            .into_iter()
            .map(|e| {
                Rect2D::new(
                    e.placement.rect[0] as f32,
                    e.placement.rect[1] as f32,
                    e.placement.rect[2] as f32,
                    e.placement.rect[3] as f32,
                )
            })
            .collect()
    }

    /// Whether any live overlay requests grab dismissal (`grab == true`).
    #[must_use]
    pub(crate) fn has_grab(&self) -> bool {
        self.entries.values().any(|e| e.placement.grab)
    }

    /// Drain texture IDs of removed overlays for `StageCompositor::unregister_texture`.
    pub(crate) fn take_stale_texture_ids(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.stale_textures)
    }

    /// Drain both stale and live overlay texture IDs (used on provider teardown).
    pub(crate) fn drain_all_texture_ids(&mut self) -> Vec<u64> {
        let mut ids = std::mem::take(&mut self.stale_textures);
        for entry in self.entries.values_mut() {
            if let Some(tex) = entry.texture_id.take() {
                ids.push(tex);
            }
        }
        ids
    }

    /// Drop all overlays on pane close/disconnect, returning `(immediate_gpu_releases,
    /// retired_displayed_gpu)` and queuing all allocated texture IDs as stale.
    pub(crate) fn close_all(&mut self) -> (Vec<OverlayGpuRelease>, Vec<OverlayGpuRelease>) {
        let mut immediate = Vec::new();
        let mut retired = Vec::new();
        for (_, mut entry) in self.entries.drain() {
            if let Some(tex) = entry.texture_id {
                self.stale_textures.push(tex);
            }
            let (immediate_releases, retired_displayed) = gpu_releases(&mut entry);
            immediate.extend(immediate_releases);
            if let Some(r) = retired_displayed {
                retired.push(r);
            }
        }
        (immediate, retired)
    }
}
