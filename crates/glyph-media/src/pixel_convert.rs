//! Platform-neutral CPU pixel-format conversion helpers (BGRA <-> RGBA and color-range-accurate
//! BT.709 NV12 -> RGBA) shared by `g3d-desk` capture/snapshots across Linux and macOS.

use crate::{MediaColorInfo, MediaFrameInput};

/// Swap red and blue channels in place across packed 4-byte-per-pixel RGBA/BGRA bytes.
pub fn swap_rb_in_place(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

/// Convert packed or strided 8-bit BGRA (`[B, G, R, A]`) into tightly packed RGBA (`[R, G, B, A]`).
///
/// # Errors
/// Returns an error if dimensions are zero or `stride`/`src` are too small.
pub fn bgra_to_rgba(src: &[u8], width: u16, height: u16, stride: u32) -> Result<Vec<u8>, String> {
    let w = usize::from(width);
    let h = usize::from(height);
    if w == 0 || h == 0 {
        return Err(format!("empty BGRA frame {w}x{h}"));
    }
    let row_bytes = w * 4;
    let stride = stride as usize;
    if stride < row_bytes {
        return Err(format!("BGRA stride {stride} < row bytes {row_bytes}"));
    }
    let needed = stride
        .checked_mul(h)
        .ok_or_else(|| "BGRA stride overflow".to_owned())?;
    if src.len() < needed {
        return Err(format!("BGRA buffer truncated: {} < {needed}", src.len()));
    }
    let mut out = Vec::with_capacity(row_bytes * h);
    for y in 0..h {
        let row = &src[y * stride..y * stride + row_bytes];
        for px in row.as_chunks::<4>().0 {
            out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    Ok(out)
}

/// Convert 2-plane NV12 (`Y` + interleaved `UV`) into tightly packed RGBA (`[R, G, B, 255]`),
/// honoring BT.709 limited/video range (`Y [16..235]`, `Cb/Cr [16..240]`) vs full/PC range
/// (`[0..255]`) according to `color_info`.
///
/// # Errors
/// Returns an error if dimensions are zero or plane strides/lengths are too small.
pub fn nv12_to_rgba(
    y_plane: &[u8],
    uv_plane: &[u8],
    width: u16,
    height: u16,
    y_stride: u32,
    uv_stride: u32,
    color_info: MediaColorInfo,
) -> Result<Vec<u8>, String> {
    let w = usize::from(width);
    let h = usize::from(height);
    if w == 0 || h == 0 {
        return Err(format!("empty NV12 frame {w}x{h}"));
    }
    let ys = y_stride as usize;
    let uvs = uv_stride as usize;
    let uv_h = h.div_ceil(2);
    let uv_row_bytes = w.div_ceil(2) * 2;
    let y_needed = ys
        .checked_mul(h)
        .ok_or_else(|| "NV12 Y stride overflow".to_owned())?;
    let uv_needed = uvs
        .checked_mul(uv_h)
        .ok_or_else(|| "NV12 UV stride overflow".to_owned())?;
    if ys < w || uvs < uv_row_bytes || y_plane.len() < y_needed || uv_plane.len() < uv_needed {
        return Err("NV12 plane dimensions or strides invalid".to_owned());
    }

    let full_range = color_info.is_full_range();
    let mut out = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        let y_row = &y_plane[row * ys..row * ys + w];
        let uv_row = &uv_plane[(row / 2) * uvs..(row / 2) * uvs + uv_row_bytes];
        for (col, &y_sample) in y_row.iter().enumerate() {
            let y_raw = f32::from(y_sample);
            let uv_idx = (col / 2) * 2;
            let cb_raw = f32::from(uv_row[uv_idx]);
            let cr_raw = f32::from(uv_row[uv_idx + 1]);

            let (r, g, b) = if full_range {
                // ITU-R BT.709 full range: Y in [0, 255], Cb/Cr in [0, 255] centered at 128.
                let y = y_raw;
                let cb = cb_raw - 128.0;
                let cr = cr_raw - 128.0;
                (
                    y + 1.5748 * cr,
                    y - 0.1873 * cb - 0.4681 * cr,
                    y + 1.8556 * cb,
                )
            } else {
                // ITU-R BT.709 limited/video range: Y in [16, 235], Cb/Cr in [16, 240].
                let y = (y_raw - 16.0) * (255.0 / 219.0);
                let cb = (cb_raw - 128.0) * (255.0 / 224.0);
                let cr = (cr_raw - 128.0) * (255.0 / 224.0);
                (
                    y + 1.5748 * cr,
                    y - 0.1873 * cb - 0.4681 * cr,
                    y + 1.8556 * cb,
                )
            };
            out.push(r.round().clamp(0.0, 255.0) as u8);
            out.push(g.round().clamp(0.0, 255.0) as u8);
            out.push(b.round().clamp(0.0, 255.0) as u8);
            out.push(255);
        }
    }
    Ok(out)
}

/// Convert a CPU [`MediaFrameInput`] (`BgraCpu` or `Nv12Cpu`) into tightly packed RGBA bytes for
/// image encoding (e.g. `g3d-desk` snapshots).
///
/// # Errors
/// Returns an error if the frame variant is non-CPU or has invalid geometry/strides.
pub fn frame_to_rgba(frame: &MediaFrameInput) -> Result<(u32, u32, Vec<u8>), String> {
    match frame {
        MediaFrameInput::BgraCpu {
            width,
            height,
            stride,
            data,
            ..
        } => {
            let rgba = bgra_to_rgba(data, *width, *height, *stride)?;
            Ok((u32::from(*width), u32::from(*height), rgba))
        }
        MediaFrameInput::Nv12Cpu {
            width,
            height,
            y_stride,
            uv_stride,
            color_info,
            y_plane,
            uv_plane,
            ..
        } => {
            let rgba = nv12_to_rgba(
                y_plane,
                uv_plane,
                *width,
                *height,
                *y_stride,
                *uv_stride,
                *color_info,
            )?;
            Ok((u32::from(*width), u32::from(*height), rgba))
        }
        #[cfg(target_os = "macos")]
        MediaFrameInput::CvPixelBuffer { .. } => {
            Err("frame_to_rgba requires CPU BgraCpu or Nv12Cpu input".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_rgba_respects_stride_and_swaps_channels() {
        // 2x1 frame with 4 bytes of trailing row padding (stride = 12).
        let src = [
            10, 20, 30, 255, // px0: B=10, G=20, R=30, A=255
            40, 50, 60, 128, // px1: B=40, G=50, R=60, A=128
            99, 99, 99, 99, // padding
        ];
        let rgba = bgra_to_rgba(&src, 2, 1, 12).expect("convert");
        assert_eq!(rgba, vec![30, 20, 10, 255, 60, 50, 40, 128]);
    }

    #[test]
    fn nv12_to_rgba_distinguishes_bt709_limited_and_full_ranges() {
        // Pure black in BT.709 limited is Y=16, UV=128 -> RGB (0, 0, 0);
        // in BT.709 full, Y=16, UV=128 -> RGB (16, 16, 16).
        let y_black = [16u8; 4];
        let uv_neutral = [128u8, 128];
        let lim_black = nv12_to_rgba(
            &y_black,
            &uv_neutral,
            2,
            2,
            2,
            2,
            MediaColorInfo::Bt709Limited,
        )
        .expect("limited black");
        assert_eq!(&lim_black[0..4], &[0, 0, 0, 255]);

        let full_dark = nv12_to_rgba(&y_black, &uv_neutral, 2, 2, 2, 2, MediaColorInfo::Bt709Full)
            .expect("full dark");
        assert_eq!(&full_dark[0..4], &[16, 16, 16, 255]);

        // Pure white in BT.709 limited is Y=235, UV=128 -> RGB (255, 255, 255).
        let y_white = [235u8; 4];
        let lim_white = nv12_to_rgba(
            &y_white,
            &uv_neutral,
            2,
            2,
            2,
            2,
            MediaColorInfo::Bt709Limited,
        )
        .expect("limited white");
        assert_eq!(&lim_white[0..4], &[255, 255, 255, 255]);
    }
}
