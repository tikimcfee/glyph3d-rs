//! Viewport, crop, child-surface, and popup data types for [`WaylandSurfaceProvider`].

use super::*;

/// What one toplevel texture holds and how it maps onto the surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FrameMeta {
    /// The committed buffer's size in px.
    pub(super) buf: (u32, u32),
    /// The surface's logical size (`wp_viewport` destination or buffer / scale).
    pub(super) logical: Option<(u32, u32)>,
    /// `wp_viewport` source crop in buffer px.
    pub(super) src_crop: Option<(f64, f64, f64, f64)>,
    /// The texture is already this `wl_shm` buffer cropped (on the CPU, at scale 1) to the
    /// window geometry at this surface-local origin.
    pub(super) cpu_crop: Option<(u32, u32)>,
}

impl FrameMeta {
    /// How the texture maps onto the content rect, with `geometry` the current window geometry
    /// (applied here unless the CPU already cropped to it).
    pub(super) fn view(&self, geometry: Option<(i32, i32, u32, u32)>) -> ContentView {
        if self.buf.0 == 0 || self.buf.1 == 0 {
            return ContentView {
                src: None,
                scale: (1.0, 1.0),
                origin: (0.0, 0.0),
                logical: (0.0, 0.0),
            };
        }
        let (bw, bh) = (f64::from(self.buf.0), f64::from(self.buf.1));
        if let Some((ox, oy)) = self.cpu_crop {
            return ContentView {
                src: None,
                scale: (1.0, 1.0),
                origin: (f64::from(ox), f64::from(oy)),
                logical: (bw, bh),
            };
        }
        let (sx, sy, sw, sh) = clamp_crop(self.src_crop, bw, bh);
        let (lw, lh) = self
            .logical
            .filter(|l| l.0 > 0 && l.1 > 0)
            .map_or((sw, sh), |l| (f64::from(l.0), f64::from(l.1)));
        let k = (sw / lw.max(1.0), sh / lh.max(1.0));
        let (ox, oy, cw, ch) = geometry
            .map(|(gx, gy, gw, gh)| {
                let x0 = f64::from(gx).clamp(0.0, lw);
                let y0 = f64::from(gy).clamp(0.0, lh);
                let x1 = (f64::from(gx) + f64::from(gw)).clamp(0.0, lw);
                let y1 = (f64::from(gy) + f64::from(gh)).clamp(0.0, lh);
                (x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
            })
            .filter(|g| g.2 > 0.0 && g.3 > 0.0)
            .unwrap_or((0.0, 0.0, lw, lh));
        let rect = [sx + ox * k.0, sy + oy * k.1, cw * k.0, ch * k.1];
        let whole = rect == [0.0, 0.0, bw, bh];
        ContentView {
            src: (!whole).then(|| rect.map(|v| v as f32)),
            scale: k,
            origin: (ox, oy),
            logical: (lw, lh),
        }
    }

    /// Apply a buffer-less commit's viewport state (a CPU-cropped texture keeps its crop until
    /// the next frame).
    pub(super) fn update(
        &mut self,
        logical: Option<(u32, u32)>,
        src_crop: Option<(f64, f64, f64, f64)>,
    ) {
        if self.cpu_crop.is_none() {
            self.logical = logical;
            self.src_crop = src_crop;
        }
    }
}

/// How the toplevel's shown texture maps onto its window's content rect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ContentView {
    /// Texel crop shown (`None`: the whole texture).
    pub(super) src: Option<[f32; 4]>,
    /// Texels per logical px.
    pub(super) scale: (f64, f64),
    /// Surface-local logical position of the content rect's top-left.
    pub(super) origin: (f64, f64),
    /// The surface's logical size.
    pub(super) logical: (f64, f64),
}

/// A child surface's `wp_viewport` state as its frame carried it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct ChildView {
    pub(super) logical: Option<(u32, u32)>,
    pub(super) src_crop: Option<(f64, f64, f64, f64)>,
}

/// A parent's subsurfaces bottom to top with offsets (`None` marks the parent itself), as
/// [`WaylandEvent::SubsurfaceTree`] carries it.
pub type SubsurfaceStack = Vec<Option<(SurfaceKey, (i32, i32))>>;

/// What a popup or subsurface upload carries.
#[derive(Debug)]
pub enum ChildContent {
    /// A `wl_shm` frame to upload.
    Pixels(PixelFrame),
    /// A DMA-BUF to import zero-copy. Only Linux makes one; matching it stays portable.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "DMA-BUF children are Linux-only")
    )]
    Gpu(GpuSurfaceHandle),
}

/// One popup or subsurface frame for the app to upload or import into `StageCompositor`
/// texture `texture_id`, then report with [`WaylandSurfaceProvider::mark_child_presented`].
#[derive(Debug)]
pub struct ChildSurfaceUpload {
    pub texture_id: u64,
    pub surface_key: SurfaceKey,
    pub content: ChildContent,
}

/// Texture and buffer state of one popup or subsurface.
#[derive(Debug, Default)]
pub(super) struct ChildSurface {
    pub(super) texture_id: Option<u64>,
    pub(super) size_px: (u32, u32),
    pub(super) premultiplied: bool,
    pub(super) presented: bool,
    pub(super) pending: Option<(ChildContent, Option<DmabufRef>)>,
    /// Taken for upload, not yet reported presented.
    pub(super) in_flight: Option<DmabufRef>,
    /// The DMA-BUF the texture shows (held until replaced, then retired for GPU-completion wait).
    pub(super) displayed: Option<DmabufRef>,
    /// Viewport state of the pending, in-flight and shown frames.
    pub(super) pending_view: ChildView,
    pub(super) in_flight_view: ChildView,
    pub(super) view: ChildView,
    /// The latest committed input region (surface-local logical px).
    pub(super) input_region: Option<Vec<InputRegionOp>>,
}

impl ChildSurface {
    /// Logical size of the shown frame (the texture size without a viewport destination).
    pub(super) fn logical(&self) -> (f64, f64) {
        self.view.logical.filter(|l| l.0 > 0 && l.1 > 0).map_or(
            (f64::from(self.size_px.0), f64::from(self.size_px.1)),
            |l| (f64::from(l.0), f64::from(l.1)),
        )
    }

    /// Texel crop of the shown frame (`None`: the whole texture).
    pub(super) fn src_rect(&self) -> Option<[f32; 4]> {
        let (w, h) = (f64::from(self.size_px.0), f64::from(self.size_px.1));
        let r = clamp_crop(self.view.src_crop, w, h);
        (r != (0.0, 0.0, w, h)).then(|| [r.0, r.1, r.2, r.3].map(|v| v as f32))
    }

    /// Whether surface-local `(x, y)` takes pointer input (a child with no frame on screen takes
    /// none).
    pub(super) fn accepts(&self, x: f64, y: f64) -> bool {
        let (w, h) = self.logical();
        self.presented && region_contains(self.input_region.as_deref(), w, h, x, y)
    }
}

/// An open `xdg_popup`: where it sits relative to its parent's window geometry.
#[derive(Debug, Clone, Copy)]
pub(super) struct PopupState {
    pub(super) parent: SurfaceKey,
    pub(super) rect: (i32, i32, u32, u32),
    pub(super) grab: bool,
    /// The popup's own `set_window_geometry` (its CSD shadow margin).
    pub(super) geometry: Option<(i32, i32, u32, u32)>,
}
