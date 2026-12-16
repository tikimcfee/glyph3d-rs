//! A Wayland window's frames: wl_shm buffers as pixel frames (format, geometry crop, input
//! regions), the DMA-BUF and wl_shm commits of the toplevel and its children, and buffer release.

use super::*;

/// Convert a committed `wl_shm` buffer into a [`PixelFrame`]: `ARGB8888` is little-endian
/// BGRA with premultiplied alpha, `XRGB8888` is BGRX drawn opaque.
pub fn shm_to_pixel_frame(frame: ShmFrame) -> Result<PixelFrame, String> {
    let (format, premultiplied) = match frame.format {
        ShmFormat::Argb8888 => (PixelFormat::Bgra8, true),
        ShmFormat::Xrgb8888 => (PixelFormat::Xrgb8, false),
    };
    let pf = PixelFrame {
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
        format,
        premultiplied,
        data: frame.data,
    };
    validate_frame(&pf)?;
    Ok(pf)
}

/// Convert a committed `wl_shm` buffer into a [`PixelFrame`], optionally cropping to a
/// client's `xdg_surface.set_window_geometry` rect (strips CSD shadow margins).
pub fn shm_to_pixel_frame_cropped(
    frame: ShmFrame,
    geometry: Option<(i32, i32, u32, u32)>,
) -> Result<PixelFrame, String> {
    let pf = shm_to_pixel_frame(frame)?;
    let Some((x0, y0, cw, ch)) = geometry_crop(pf.width, pf.height, geometry) else {
        return Ok(pf);
    };
    let dst_stride = cw * 4;
    let mut data = Vec::with_capacity((dst_stride as usize) * (ch as usize));
    let src_stride = pf.stride as usize;
    let row_bytes = dst_stride as usize;
    let x_off = (x0 as usize) * 4;
    for row in 0..(ch as usize) {
        let start = ((y0 as usize) + row) * src_stride + x_off;
        data.extend_from_slice(&pf.data[start..start + row_bytes]);
    }
    Ok(PixelFrame {
        width: cw,
        height: ch,
        stride: dst_stride,
        format: pf.format,
        premultiplied: pf.premultiplied,
        data,
    })
}

/// The part of a `width`x`height` buffer (at scale 1) a window geometry keeps, as
/// `(x, y, width, height)`; `None` when there is nothing to crop (no geometry, a geometry outside
/// the buffer, or one covering all of it).
pub(super) fn geometry_crop(
    width: u32,
    height: u32,
    geometry: Option<(i32, i32, u32, u32)>,
) -> Option<(u32, u32, u32, u32)> {
    let (gx, gy, gw, gh) = geometry?;
    let x0 = gx.max(0).unsigned_abs();
    let y0 = gy.max(0).unsigned_abs();
    if x0 >= width || y0 >= height || gw == 0 || gh == 0 {
        return None;
    }
    let cw = gw.min(width - x0);
    let ch = gh.min(height - y0);
    (x0 != 0 || y0 != 0 || cw != width || ch != height).then_some((x0, y0, cw, ch))
}

/// Whether surface-local point `(x, y)` is in a committed `wl_surface` input region: always
/// clipped to the `w`x`h` surface; `None` is the whole surface; otherwise the ops apply in order
/// from an empty region, so `Some(&[])` takes no input (click-through).
#[must_use]
pub fn region_contains(ops: Option<&[InputRegionOp]>, w: f64, h: f64, x: f64, y: f64) -> bool {
    if !(x >= 0.0 && y >= 0.0 && x < w && y < h) {
        return false;
    }
    let Some(ops) = ops else {
        return true;
    };
    let mut inside = false;
    for op in ops {
        let (rx, ry) = (f64::from(op.x), f64::from(op.y));
        let hit =
            x >= rx && y >= ry && x < rx + f64::from(op.width) && y < ry + f64::from(op.height);
        if hit {
            inside = op.add;
        }
    }
    inside
}

/// A viewport source crop clamped into a `w`x`h` buffer, as `(x, y, width, height)`; the whole
/// buffer for `None` or a crop with no area inside it.
pub(super) fn clamp_crop(
    src: Option<(f64, f64, f64, f64)>,
    w: f64,
    h: f64,
) -> (f64, f64, f64, f64) {
    src.and_then(|(x, y, cw, ch)| {
        let (x0, y0) = (x.clamp(0.0, w), y.clamp(0.0, h));
        let (x1, y1) = ((x + cw).clamp(0.0, w), (y + ch).clamp(0.0, h));
        (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
    })
    .unwrap_or((0.0, 0.0, w, h))
}

impl WaylandSurfaceProvider {
    pub(super) fn buffer_done_immediate(
        &mut self,
        surface: SurfaceKey,
        (buffer_id, commit_id): DmabufRef,
    ) {
        self.outbox.push(WaylandCommand::BufferDone {
            surface,
            buffer_id,
            commit_id,
        });
    }

    pub(super) fn retire_displayed_buffer(
        &mut self,
        surface: SurfaceKey,
        (buffer_id, commit_id): DmabufRef,
    ) {
        self.retired_buffers.push((surface, buffer_id, commit_id));
    }

    /// Answers every held DMA-BUF (immediately for unsampled buffers, via `retired_buffers` for
    /// displayed ones) and forgets every child (their textures go stale).
    pub(super) fn release_all(&mut self) {
        let key = self.key;
        for token in [
            self.gpu_pending.take().map(|(_, t)| t),
            self.gpu_in_flight.take(),
        ]
        .into_iter()
        .flatten()
        {
            self.buffer_done_immediate(key, token);
        }
        self.gpu_pending_meta = None;
        self.gpu_in_flight_meta = None;
        if let Some(displayed) = self.gpu_displayed.take() {
            self.retire_displayed_buffer(key, displayed);
        }
        let kids: Vec<SurfaceKey> = self.children.keys().copied().collect();
        for k in kids {
            self.drop_child(k);
        }
        self.trees.clear();
        self.popups.clear();
        self.pointer_target = None;
    }

    /// Record that the last taken DMA-BUF ([`SurfaceProvider::take_gpu_surface`]) now backs the
    /// toplevel's texture. The DMA-BUF it replaces on screen is retired to wait for GPU completion.
    pub fn mark_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool) {
        self.pixels.mark_gpu_presented(width, height, premultiplied);
        self.dmabuf_frames_presented += 1;
        self.shown_meta = Some(self.gpu_in_flight_meta.take().unwrap_or(FrameMeta {
            buf: (width, height),
            logical: None,
            src_crop: None,
            cpu_crop: None,
        }));
        let shown = self.gpu_in_flight.take();
        if shown.is_some() {
            if let Some(old) = std::mem::replace(&mut self.gpu_displayed, shown) {
                self.retire_displayed_buffer(self.key, old);
            }
        }
    }

    /// Release the toplevel's in-flight DMA-BUF immediately when GPU import fails and cancel its
    /// pending commit so `WmState` is not told a failed frame succeeded.
    pub fn mark_gpu_import_failed(&mut self) {
        self.pixels.cancel_pending_commit();
        self.gpu_in_flight_meta = None;
        if let Some(token) = self.gpu_in_flight.take() {
            self.buffer_done_immediate(self.key, token);
        }
    }

    /// Record that a `wl_shm` CPU frame now backs the toplevel's texture; retires any previously
    /// displayed DMA-BUF once the replacement SHM frame is actually uploaded.
    pub fn mark_shm_presented(&mut self, frame: &PixelFrame) {
        self.pixels.mark_presented(frame);
        self.shm_frames_presented += 1;
        self.shown_meta = Some(self.shm_in_flight_meta.take().unwrap_or(FrameMeta {
            buf: (frame.width, frame.height),
            logical: None,
            src_crop: None,
            cpu_crop: None,
        }));
        if let Some(old) = self.gpu_displayed.take() {
            self.retire_displayed_buffer(self.key, old);
        }
    }

    /// A popup or subsurface committed a `wl_shm` buffer.
    pub(super) fn child_shm(&mut self, surface: SurfaceKey, mut frame: ShmFrame) {
        let view = ChildView {
            logical: frame.logical_size,
            src_crop: frame.src_crop,
        };
        let input_region = frame.input_region.take();
        match shm_to_pixel_frame(frame) {
            Ok(pf) => self.child_frame(surface, ChildContent::Pixels(pf), None, view, input_region),
            Err(err) => log::warn!(
                "glyph-host: wayland child surface {surface:?} sent an unusable buffer: {err}"
            ),
        }
    }

    /// The toplevel committed a `wl_shm` buffer: it replaces any DMA-BUF not yet shown.
    pub(super) fn toplevel_shm(&mut self, mut frame: ShmFrame) {
        self.input_region = frame.input_region.take();
        let buf = (frame.width, frame.height);
        // At scale 1 without a crop the CPU strips the CSD margins; otherwise the whole
        // buffer is uploaded and cropped and scaled on the GPU.
        let plain = frame.src_crop.is_none() && frame.logical_size.is_none_or(|l| l == buf);
        let cpu_crop = geometry_crop(buf.0, buf.1, self.window_geometry)
            .filter(|_| plain)
            .map(|(x, y, _, _)| (x, y));
        let meta = FrameMeta {
            buf,
            logical: frame.logical_size,
            src_crop: frame.src_crop,
            cpu_crop,
        };
        let converted = if cpu_crop.is_some() {
            shm_to_pixel_frame_cropped(frame, self.window_geometry)
        } else {
            shm_to_pixel_frame(frame)
        };
        match converted {
            Ok(pf) => {
                self.pixels.push_frame(pf, None);
                self.shm_pending_meta = Some(meta);
                self.gpu_pending_meta = None;
                self.gpu_in_flight_meta = None;
                // Release any unsampled DMA-BUFs immediately; keep `gpu_displayed` intact
                // until the replacement SHM frame actually uploads (`mark_shm_presented`).
                let key = self.key;
                for token in [
                    self.gpu_pending.take().map(|(_, t)| t),
                    self.gpu_in_flight.take(),
                ]
                .into_iter()
                .flatten()
                {
                    self.buffer_done_immediate(key, token);
                }
            }
            Err(err) => log::warn!(
                "glyph-host: wayland surface {:?} sent an unusable buffer: {err}",
                self.key
            ),
        }
    }

    /// The toplevel or a child committed a DMA-BUF.
    #[cfg(target_os = "linux")]
    pub(super) fn commit_dmabuf(&mut self, surface: SurfaceKey, mut frame: DmabufFrame) {
        let input_region = frame.input_region.take();
        let (logical, src_crop) = (frame.logical_size, frame.src_crop);
        let (handle, token) = dmabuf_handle(frame);
        if surface != self.key {
            let view = ChildView { logical, src_crop };
            self.child_frame(
                surface,
                ChildContent::Gpu(handle),
                Some(token),
                view,
                input_region,
            );
            return;
        }
        self.input_region = input_region;
        let (w, h) = handle.size_px();
        if let Some((_, old)) = self.gpu_pending.replace((handle, token)) {
            self.buffer_done_immediate(surface, old);
        }
        self.gpu_pending_meta = Some(FrameMeta {
            buf: (w, h),
            logical,
            src_crop,
            cpu_crop: None,
        });
        self.shm_pending_meta = None;
        // Drops any older un-uploaded wl_shm frame and arms one unified monotonic commit.
        self.pixels.push_gpu_frame(w, h, None);
    }

    /// A commit without a new buffer changed the surface's size, crop or input region.
    pub(super) fn surface_state(
        &mut self,
        surface: SurfaceKey,
        logical_size: Option<(u32, u32)>,
        src_crop: Option<(f64, f64, f64, f64)>,
        input_region: Option<Vec<InputRegionOp>>,
    ) {
        // Newer than every frame received so far: it applies to all of them.
        if surface == self.key {
            self.input_region = input_region;
            for m in [
                &mut self.shm_pending_meta,
                &mut self.shm_in_flight_meta,
                &mut self.gpu_pending_meta,
                &mut self.gpu_in_flight_meta,
                &mut self.shown_meta,
            ]
            .into_iter()
            .flatten()
            {
                m.update(logical_size, src_crop);
            }
        } else if let Some(c) = self.children.get_mut(&surface) {
            let view = ChildView {
                logical: logical_size,
                src_crop,
            };
            c.input_region = input_region;
            c.pending_view = view;
            c.in_flight_view = view;
            c.view = view;
        }
    }
}
