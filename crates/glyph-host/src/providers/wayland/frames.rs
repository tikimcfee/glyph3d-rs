//! wl_shm frames as pixel frames: format, geometry crop, and input regions.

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
