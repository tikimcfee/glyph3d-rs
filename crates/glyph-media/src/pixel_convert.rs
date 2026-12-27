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
        .checked_mul(h - 1)
        .and_then(|v| v.checked_add(row_bytes))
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
/// Accepts both full `stride * height` buffers and last-row-unpadded `stride * (height - 1) + row_bytes`
/// buffers, as well as both `h / 2` (PipeWire) and `ceil(h / 2)` UV plane row counts for odd heights.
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
    let min_uv_rows = (h / 2).max(1);
    let uv_row_bytes = w.div_ceil(2) * 2;
    let y_needed = ys
        .checked_mul(h - 1)
        .and_then(|v| v.checked_add(w))
        .ok_or_else(|| "NV12 Y stride overflow".to_owned())?;
    let uv_needed = uvs
        .checked_mul(min_uv_rows - 1)
        .and_then(|v| v.checked_add(uv_row_bytes))
        .ok_or_else(|| "NV12 UV stride overflow".to_owned())?;
    if ys < w || uvs < uv_row_bytes || y_plane.len() < y_needed || uv_plane.len() < uv_needed {
        return Err("NV12 plane dimensions or strides invalid".to_owned());
    }
    let available_uv_rows = ((uv_plane.len() - uv_row_bytes) / uvs) + 1;

    let full_range = color_info.is_full_range();
    let mut out = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        let y_row = &y_plane[row * ys..row * ys + w];
        let uv_r = (row / 2).min(available_uv_rows - 1);
        let uv_row = &uv_plane[uv_r * uvs..uv_r * uvs + uv_row_bytes];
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

/// Convert a CPU [`MediaFrameInput`] (`BgraCpu` or `Nv12Cpu`) into tightly packed opaque RGBA
/// bytes for image encoding (e.g. `g3d-desk` snapshots).
///
/// Desktop capture frames may arrive as `BGRx` with undefined/zero `x` bytes, so output alpha is
/// forced to `255` (use [`bgra_to_rgba`] directly when preserving cursor/surface alpha).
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
            let mut rgba = bgra_to_rgba(data, *width, *height, *stride)?;
            for px in rgba.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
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
        #[cfg(target_os = "linux")]
        MediaFrameInput::DmaBuf(dmabuf) => crate::linux_cuda::readback_dmabuf_to_rgba(dmabuf),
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
    fn bgra_to_rgba_accepts_padded_stride_without_trailing_last_row_padding() {
        // Matches PipeWire `pw_capture` (`needed = stride*(h-1) + row_bytes`):
        // 2x2 frame with stride = 12 (4 bytes padding after row 0, NO trailing padding after row 1).
        let src = [
            10, 20, 30, 255, 40, 50, 60, 200, // row 0 (8 B)
            0xaa, 0xbb, 0xcc, 0xdd, // row 0 stride padding (4 B)
            1, 2, 3, 255, 4, 5, 6, 128, // row 1 (8 B, buffer ends right here = 20 B < 24 B)
        ];
        let rgba = bgra_to_rgba(&src, 2, 2, 12).expect("last-row-unpadded BGRA must succeed");
        assert_eq!(
            rgba,
            vec![
                30, 20, 10, 255, 60, 50, 40, 200, // row 0
                3, 2, 1, 255, 6, 5, 4, 128, // row 1
            ]
        );
    }

    #[test]
    fn frame_to_rgba_forces_opaque_alpha_for_bgrx_snapshots() {
        // BGRx with undefined x=0 byte and unpadded last row (stride = 12, len = 20).
        let frame = MediaFrameInput::BgraCpu {
            width: 2,
            height: 2,
            stride: 12,
            pts_us: 0,
            data: vec![
                10, 20, 30, 0, 40, 50, 60, 0, 0, 0, 0, 0, // row 0 + padding
                70, 80, 90, 0, 11, 22, 33, 0, // row 1 (no trailing padding)
            ],
        };
        let (w, h, rgba) = frame_to_rgba(&frame).expect("frame_to_rgba");
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            rgba,
            vec![
                30, 20, 10, 255, 60, 50, 40, 255, //
                90, 80, 70, 255, 33, 22, 11, 255, //
            ]
        );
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

    #[test]
    fn nv12_to_rgba_handles_padded_stride_odd_dims_and_bt709_chroma() {
        // 1. Non-neutral BT.709 limited-range primaries (distinguishes BT.709 vs BT.601 & Cb/Cr order).
        // Pure red (255, 0, 0) in BT.709 limited: Y=63, Cb=102, Cr=240.
        let red = nv12_to_rgba(
            &[63u8; 4],
            &[102u8, 240],
            2,
            2,
            2,
            2,
            MediaColorInfo::Bt709Limited,
        )
        .expect("red");
        assert!(
            red[0] >= 253 && red[1] <= 2 && red[2] <= 2 && red[3] == 255,
            "red={:?}",
            &red[..4]
        );

        // Pure green (0, 255, 0) in BT.709 limited: Y=173, Cb=42, Cr=26.
        // (BT.601 coefficients would push R up to ~20 instead of <= 2.)
        let green = nv12_to_rgba(
            &[173u8; 4],
            &[42u8, 26],
            2,
            2,
            2,
            2,
            MediaColorInfo::Bt709Limited,
        )
        .expect("green");
        assert!(
            green[0] <= 2 && green[1] >= 253 && green[2] <= 2 && green[3] == 255,
            "green={:?}",
            &green[..4]
        );

        // Pure blue (0, 0, 255) in BT.709 limited: Y=32, Cb=240, Cr=118.
        let blue = nv12_to_rgba(
            &[32u8; 4],
            &[240u8, 118],
            2,
            2,
            2,
            2,
            MediaColorInfo::Bt709Limited,
        )
        .expect("blue");
        assert!(
            blue[0] <= 2 && blue[1] <= 2 && blue[2] >= 253 && blue[3] == 255,
            "blue={:?}",
            &blue[..4]
        );

        // 2. Odd 3x3 frame with padded strides, NO trailing last-row padding, and BOTH h/2 (1 UV row,
        //    PipeWire layout) and ceil(h/2) (2 UV rows) UV planes.
        // Y: stride=4, h=3 -> needed = 4*2 + 3 = 11 bytes.
        let y_3x3 = [
            235, 235, 235, 0xee, // row 0 + 1B pad
            235, 235, 235, 0xee, // row 1 + 1B pad
            16, 16, 16, // row 2 (no trailing pad)
        ];
        // UV row bytes for w=3 is ceil(3/2)*2 = 4; stride = 6 -> 1 row needs 4 bytes.
        let uv_1row = [128u8, 128, 128, 128];
        let out_1 = nv12_to_rgba(&y_3x3, &uv_1row, 3, 3, 4, 6, MediaColorInfo::Bt709Limited)
            .expect("odd 3x3 with h/2 UV plane");
        assert_eq!(out_1.len(), 3 * 3 * 4);
        assert_eq!(&out_1[0..4], &[255, 255, 255, 255]);
        assert_eq!(&out_1[6 * 4..7 * 4], &[0, 0, 0, 255]);

        // 2 UV rows with stride=6 and unpadded last row (len = 6 + 4 = 10): row 2 uses row 1 UV (red).
        let y_3x3_r2 = [
            235, 235, 235, 0xee, // row 0
            235, 235, 235, 0xee, // row 1
            63, 63, 63, // row 2 (red luma)
        ];
        let uv_2rows = [
            128u8, 128, 128, 128, 0xee, 0xee, // uv row 0 + 2B pad
            102, 240, 102, 240, // uv row 1 (red chroma, no trailing pad)
        ];
        let out_2 = nv12_to_rgba(
            &y_3x3_r2,
            &uv_2rows,
            3,
            3,
            4,
            6,
            MediaColorInfo::Bt709Limited,
        )
        .expect("odd 3x3 with ceil(h/2) UV plane");
        let r2_px0 = &out_2[6 * 4..7 * 4];
        assert!(
            r2_px0[0] >= 253 && r2_px0[1] <= 2 && r2_px0[2] <= 2,
            "r2_px0={r2_px0:?}"
        );
    }
}
