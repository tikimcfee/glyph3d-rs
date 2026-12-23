//! Bounded GPU RGBA8 texture readback helper (`copy_texture_to_buffer`,
//! 256-byte row-alignment padding strip, optional BGRA->RGBA swizzle, and
//! bounded device poll timeout).

use std::time::Duration;

use crate::gpu::GpuContext;

/// Copy a 4-byte-per-texel 2D `texture` (e.g. `Rgba8Unorm[Srgb]` or
/// `Bgra8Unorm[Srgb]`) to a staging buffer, wait for GPU completion within
/// `wait_limit`, strip 256-byte row alignment padding, and return tightly
/// packed RGBA8 bytes (`width * height * 4`).
///
/// When `swizzle_bgra` is `true`, each texel's red and blue channels are
/// swapped (`BGRA -> RGBA`).
///
/// Uses a bounded [`wgpu::PollType::Wait`] timeout (never
/// `PollType::wait_indefinitely()`) and returns `Err` on invalid texture
/// geometry, buffer-size overflow, GPU timeout, or map failure.
pub fn readback_rgba8(
    gpu: &GpuContext,
    texture: &wgpu::Texture,
    swizzle_bgra: bool,
    wait_limit: Duration,
) -> Result<Vec<u8>, String> {
    if texture.dimension() != wgpu::TextureDimension::D2 {
        return Err(format!(
            "readback_rgba8 requires a 2D texture, got {:?}",
            texture.dimension()
        ));
    }
    let format = texture.format();
    if format.block_copy_size(Some(wgpu::TextureAspect::All)) != Some(4) {
        return Err(format!(
            "readback_rgba8 requires a 4-byte-per-texel format, got {format:?}"
        ));
    }

    let size = texture.size();
    let (width, height) = (size.width, size.height);
    if width == 0 || height == 0 {
        return Err(format!(
            "readback_rgba8 texture has empty dimensions {width}x{height}"
        ));
    }

    let unpadded_bpr = u64::from(width)
        .checked_mul(4)
        .ok_or_else(|| format!("readback row stride overflow for width {width}"))?;
    let align = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let padded_bpr = unpadded_bpr
        .div_ceil(align)
        .checked_mul(align)
        .ok_or_else(|| format!("readback padded stride overflow for width {width}"))?;
    let padded_bpr_u32 = u32::try_from(padded_bpr)
        .map_err(|_| format!("readback padded stride {padded_bpr} exceeds u32::MAX"))?;
    let buffer_size = padded_bpr
        .checked_mul(u64::from(height))
        .ok_or_else(|| format!("readback buffer size overflow for {width}x{height}"))?;
    let max_buf = gpu.device.limits().max_buffer_size;
    if buffer_size > max_buf {
        return Err(format!(
            "readback buffer {buffer_size} bytes ({width}x{height}) exceeds device max_buffer_size ({max_buf})"
        ));
    }

    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("glyph-gpu readback"),
        size: buffer_size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("glyph-gpu readback"),
        });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bpr_u32),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let submission = gpu.queue.submit(std::iter::once(encoder.finish()));

    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    match gpu.device.poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(wait_limit),
    }) {
        Ok(_) => {}
        Err(wgpu::PollError::Timeout) => {
            return Err(format!(
                "GPU readback wait timed out after {:.3} s",
                wait_limit.as_secs_f64()
            ));
        }
        Err(e) => return Err(format!("GPU readback wait failed: {e}")),
    }
    match rx.recv_timeout(wait_limit) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(format!("GPU readback map failed: {e}")),
        Err(e) => return Err(format!("GPU readback map callback never ran: {e}")),
    }

    let data = slice
        .get_mapped_range()
        .map_err(|e| format!("GPU readback get_mapped_range failed: {e}"))?;
    let pixels = unpack_rows(
        &data,
        width as usize,
        height as usize,
        padded_bpr as usize,
        swizzle_bgra,
    );
    drop(data);
    readback.unmap();
    Ok(pixels)
}

/// Strip `padded_bpr` row padding from `mapped` and optionally swizzle BGRA -> RGBA.
fn unpack_rows(
    mapped: &[u8],
    width: usize,
    height: usize,
    padded_bpr: usize,
    swizzle_bgra: bool,
) -> Vec<u8> {
    let unpadded_bpr = width * 4;
    let mut pixels = Vec::with_capacity(unpadded_bpr * height);
    for row in 0..height {
        let start = row * padded_bpr;
        let row_bytes = &mapped[start..start + unpadded_bpr];
        if swizzle_bgra {
            for px in row_bytes.as_chunks::<4>().0 {
                pixels.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        } else {
            pixels.extend_from_slice(row_bytes);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_rows_strips_padding_and_swizzles_bgra() {
        // 2x2 image with 256-byte padded stride; sentinel 0xEE in padding must never leak.
        let mut mapped = vec![0xEEu8; 256 * 2];
        // Row 0: [B=10, G=20, R=30, A=40], [B=50, G=60, R=70, A=80]
        mapped[0..8].copy_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80]);
        // Row 1: [B=90, G=100, R=110, A=120], [B=130, G=140, R=150, A=160]
        mapped[256..264].copy_from_slice(&[90, 100, 110, 120, 130, 140, 150, 160]);

        let raw = unpack_rows(&mapped, 2, 2, 256, false);
        assert_eq!(
            raw,
            vec![10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150, 160]
        );

        let swizzled = unpack_rows(&mapped, 2, 2, 256, true);
        assert_eq!(
            swizzled,
            vec![30, 20, 10, 40, 70, 60, 50, 80, 110, 100, 90, 120, 150, 140, 130, 160]
        );
    }

    #[test]
    fn readback_rgba8_round_trips_unaligned_width_and_bgra_swizzle() {
        let gpu = crate::gpu::test_device::context();
        // 13x5 forces unpadded stride 52 != 256-byte COPY_BYTES_PER_ROW_ALIGNMENT.
        let (w, h) = (13u32, 5u32);
        let size = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        };
        let wait = Duration::from_secs(10);

        let mut expected_rgba = Vec::with_capacity((w * h * 4) as usize);
        let mut bgra_upload = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = (x * 17 + y * 5) as u8;
                let g = (x * 7 + y * 31) as u8;
                let b = (x * 11 + y * 13 + 3) as u8;
                let a = 255u8;
                expected_rgba.extend_from_slice(&[r, g, b, a]);
                bgra_upload.extend_from_slice(&[b, g, r, a]);
            }
        }

        // 1. Rgba8Unorm without swizzle.
        let rgba_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("readback test rgba"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &rgba_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &expected_rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            size,
        );
        let got_rgba = readback_rgba8(&gpu, &rgba_tex, false, wait).expect("rgba readback");
        assert_eq!(got_rgba, expected_rgba);

        // 2. Bgra8Unorm with swizzle_bgra = true recovers identical RGBA8 bytes.
        let bgra_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("readback test bgra"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &bgra_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &bgra_upload,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            size,
        );
        let got_bgra = readback_rgba8(&gpu, &bgra_tex, true, wait).expect("bgra readback");
        assert_eq!(got_bgra, expected_rgba);
    }

    #[test]
    fn readback_rgba8_rejects_non_4byte_and_non_2d_textures() {
        let gpu = crate::gpu::test_device::context();
        let wait = Duration::from_secs(5);

        let r8_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("readback test r8"),
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let err = readback_rgba8(&gpu, &r8_tex, false, wait).expect_err("must reject R8Unorm");
        assert!(err.contains("4-byte-per-texel"), "{err}");

        let tex_1d = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("readback test 1d"),
            size: wgpu::Extent3d {
                width: 4,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D1,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let err = readback_rgba8(&gpu, &tex_1d, false, wait).expect_err("must reject 1D texture");
        assert!(err.contains("2D texture"), "{err}");
    }
}
