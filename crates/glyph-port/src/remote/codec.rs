//! Pixel payload compression (`Raw`, `Rle4`, raw `Deflate`, `SOLID_FILL`) and [`TileBatch`]
//! validation/decoding into [`PixelBatch`].

use std::io::{Read, Write};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::{PixelBatch, PixelRectUpdate};

use super::protocol::{
    FrameEncoding, TileBatch, TileRect, MAX_BATCH_RECTS, MAX_DECODED_FRAME_BYTES, MAX_SCALE_FP8,
    MIN_SCALE_FP8,
};

/// Compress 4-byte pixel data using run-length encoding (`[count: u8 (1..=255), px: 4 bytes]`).
///
/// Any trailing bytes beyond an exact multiple of 4 are ignored.
#[must_use]
pub fn encode_rle4(pixels: &[u8]) -> Vec<u8> {
    let (chunks, _) = pixels.as_chunks::<4>();
    let Some((&first, rest)) = chunks.split_first() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(pixels.len().min(64 * 1024));
    let mut cur: [u8; 4] = first;
    let mut count: u8 = 1;

    for &px in rest {
        if px == cur && count < u8::MAX {
            count += 1;
        } else {
            out.push(count);
            out.extend_from_slice(&cur);
            cur = px;
            count = 1;
        }
    }
    out.push(count);
    out.extend_from_slice(&cur);
    out
}

/// Decompress an [`encode_rle4`] stream into an exact `expected_len`-byte RGBA/BGRA buffer.
///
/// Validates run counts, total decoded length, and stream framing before allocating the output
/// buffer so corrupt or malicious payloads cannot cause panics or OOM.
pub fn decode_rle4(encoded: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if !expected_len.is_multiple_of(4) {
        return Err(format!(
            "RLE4 expected_len {expected_len} is not a multiple of 4"
        ));
    }
    if expected_len > MAX_DECODED_FRAME_BYTES {
        return Err(format!(
            "RLE4 expected_len {expected_len} exceeds maximum {MAX_DECODED_FRAME_BYTES}"
        ));
    }
    if !encoded.len().is_multiple_of(5) {
        return Err(format!(
            "truncated RLE4 stream: length {} is not a multiple of 5",
            encoded.len()
        ));
    }

    // Pass 1: verify every run is valid and the exact total equals `expected_len` before allocating.
    let (runs, _) = encoded.as_chunks::<5>();
    let mut total: usize = 0;
    for chunk in runs {
        let count = chunk[0] as usize;
        if count == 0 {
            return Err("invalid RLE4 run with count 0".to_owned());
        }
        let run_bytes = count
            .checked_mul(4)
            .ok_or_else(|| "RLE4 run byte count overflow".to_owned())?;
        total = total
            .checked_add(run_bytes)
            .ok_or_else(|| "RLE4 decoded length overflow".to_owned())?;
        if total > expected_len {
            return Err(format!(
                "RLE4 decoded length exceeds expected_len ({total} > {expected_len})"
            ));
        }
    }
    if total != expected_len {
        return Err(format!(
            "RLE4 decoded length mismatch (got {total}, expected {expected_len})"
        ));
    }

    // Pass 2: materialize exact validated buffer.
    let mut out = Vec::with_capacity(expected_len);
    for chunk in runs {
        let count = chunk[0] as usize;
        let px = &chunk[1..5];
        for _ in 0..count {
            out.extend_from_slice(px);
        }
    }
    debug_assert_eq!(out.len(), expected_len);
    Ok(out)
}

/// Compress raw pixel bytes using raw RFC 1951 Deflate (`flate2`, `Compression::fast()` level 1).
pub fn encode_deflate(pixels: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(pixels)
        .map_err(|e| format!("failed encoding raw Deflate payload: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("failed finishing raw Deflate payload: {e}"))
}

/// Decompress a raw RFC 1951 Deflate stream into an exact `expected_len`-byte RGBA/BGRA buffer.
///
/// Guards against zip-bombs and truncated streams via `take(expected_len + 1)` and validates
/// `expected_len <= MAX_DECODED_FRAME_BYTES` before reading.
pub fn decode_deflate(encoded: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if !expected_len.is_multiple_of(4) {
        return Err(format!(
            "Deflate expected_len {expected_len} is not a multiple of 4"
        ));
    }
    if expected_len > MAX_DECODED_FRAME_BYTES {
        return Err(format!(
            "Deflate expected_len {expected_len} exceeds maximum {MAX_DECODED_FRAME_BYTES}"
        ));
    }
    let decoder = DeflateDecoder::new(encoded);
    let mut limited = decoder.take((expected_len as u64).saturating_add(1));
    let mut out = Vec::with_capacity(expected_len.min(64 * 1024));
    limited
        .read_to_end(&mut out)
        .map_err(|e| format!("invalid raw Deflate stream: {e}"))?;
    if out.len() > expected_len {
        return Err(format!(
            "Deflate decoded length exceeds expected_len (>{expected_len}; zip-bomb rejected)"
        ));
    }
    if out.len() != expected_len {
        return Err(format!(
            "Deflate decoded length mismatch (got {}, expected {expected_len})",
            out.len()
        ));
    }
    Ok(out)
}

/// Encode one tightly-packed 4-byte-per-pixel rectangle into a [`TileRect`], automatically
/// selecting `SOLID_FILL` (4 B), `Raw` (small rects or incompressible), `Rle4`, or raw `Deflate`
/// (level 1), falling back to `Raw` if compression saves less than 5%.
pub fn encode_tile_rect(x: u16, y: u16, w: u16, h: u16, pixels: &[u8]) -> Result<TileRect, String> {
    if w == 0 || h == 0 {
        return Err(format!("empty tile rect {w}x{h}"));
    }
    let expected = usize::from(w)
        .checked_mul(usize::from(h))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "tile rect pixel byte length overflow".to_owned())?;
    if pixels.len() != expected {
        return Err(format!(
            "tile rect {w}x{h} payload length {} != expected {expected}",
            pixels.len()
        ));
    }
    let (chunks, _) = pixels.as_chunks::<4>();
    if let Some((&first, rest)) = chunks.split_first() {
        if rest.iter().all(|&px| px == first) {
            return Ok(TileRect {
                x,
                y,
                w,
                h,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: first.to_vec(),
            });
        }
    }
    if usize::from(w) * usize::from(h) <= 64 {
        return Ok(TileRect {
            x,
            y,
            w,
            h,
            codec: FrameEncoding::Raw,
            solid_fill: false,
            payload: pixels.to_vec(),
        });
    }

    let rle = encode_rle4(pixels);
    let deflate = encode_deflate(pixels)?;
    let (best_codec, best_payload) = if deflate.len() < rle.len() {
        (FrameEncoding::Deflate, deflate)
    } else {
        (FrameEncoding::Rle4, rle)
    };
    if best_payload.len().saturating_mul(100) < expected.saturating_mul(95) {
        Ok(TileRect {
            x,
            y,
            w,
            h,
            codec: best_codec,
            solid_fill: false,
            payload: best_payload,
        })
    } else {
        Ok(TileRect {
            x,
            y,
            w,
            h,
            codec: FrameEncoding::Raw,
            solid_fill: false,
            payload: pixels.to_vec(),
        })
    }
}

/// Generic scanline cover check over any rectangle slice that avoids allocating an intermediate
/// rect-bounds `Vec`.
///
/// Accepts either one full-surface rect (O(N) bounds check, zero heap allocation) or an
/// exact/overlapping multi-rect cover (e.g. 4 quadrants) via scanline interval merging,
/// rejecting any out-of-bounds/empty rect or partial-only `FULL_FRAME`.
#[must_use]
pub(crate) fn full_frame_rects_cover_surface<T>(
    surface_w: u32,
    surface_h: u32,
    rects: &[T],
    bounds: impl Fn(&T) -> (u32, u32, u32, u32),
) -> bool {
    if surface_w == 0 || surface_h == 0 || rects.is_empty() {
        return false;
    }
    let mut area_sum: u64 = 0;
    let mut has_full = false;
    for rect in rects {
        let (x, y, w, h) = bounds(rect);
        if w == 0 || h == 0 {
            return false;
        }
        let Some(x1) = x.checked_add(w) else {
            return false;
        };
        let Some(y1) = y.checked_add(h) else {
            return false;
        };
        if x1 > surface_w || y1 > surface_h {
            return false;
        }
        if x == 0 && y == 0 && w == surface_w && h == surface_h {
            has_full = true;
        }
        area_sum = area_sum.saturating_add(u64::from(w) * u64::from(h));
    }
    if has_full {
        return true;
    }
    let surface_area = u64::from(surface_w) * u64::from(surface_h);
    if area_sum < surface_area {
        return false;
    }

    let mut ys: Vec<u32> = Vec::with_capacity(rects.len() * 2);
    for rect in rects {
        let (_, y, _, h) = bounds(rect);
        ys.push(y);
        ys.push(y + h);
    }
    ys.sort_unstable();
    ys.dedup();
    if ys.first() != Some(&0) || ys.last() != Some(&surface_h) {
        return false;
    }

    let mut xs: Vec<(u32, u32)> = Vec::with_capacity(rects.len());
    for pair in ys.windows(2) {
        let (y0, y1) = (pair[0], pair[1]);
        if y0 == y1 {
            continue;
        }
        xs.clear();
        for rect in rects {
            let (rx, ry, rw, rh) = bounds(rect);
            if ry <= y0 && ry + rh >= y1 {
                xs.push((rx, rx + rw));
            }
        }
        xs.sort_unstable_by_key(|&(x0, _)| x0);
        let mut covered_x = 0u32;
        for &(x0, x1) in &xs {
            if x0 > covered_x {
                return false;
            }
            covered_x = covered_x.max(x1);
            if covered_x >= surface_w {
                break;
            }
        }
        if covered_x < surface_w {
            return false;
        }
    }
    true
}

/// Verify that a `FULL_FRAME` rect set completely covers every pixel of `(0, 0, surface_w, surface_h)`.
///
/// Accepts either one full-surface rect (O(1) fast path) or an exact/overlapping multi-rect
/// cover (e.g. 4 quadrants) via scanline interval merging, rejecting partial-only `FULL_FRAME`s
/// that would drop older queued patches or leave freshly allocated textures uninitialized.
#[must_use]
pub fn full_frame_covers_surface(
    surface_w: u32,
    surface_h: u32,
    rects: &[(u32, u32, u32, u32)],
) -> bool {
    full_frame_rects_cover_surface(surface_w, surface_h, rects, |&r| r)
}

/// Validate and decode a wire [`TileBatch`] into an atomic CPU [`PixelBatch`].
pub fn decode_tile_batch(batch: TileBatch, max_dim: u32) -> Result<PixelBatch, String> {
    let dim_cap = max_dim.clamp(1, MAX_RING_DIM);
    if batch.surface_w == 0
        || u32::from(batch.surface_w) > dim_cap
        || batch.surface_h == 0
        || u32::from(batch.surface_h) > dim_cap
    {
        return Err(format!(
            "remote TileBatch dimensions {}x{} out of range 1..={dim_cap}",
            batch.surface_w, batch.surface_h
        ));
    }
    if batch.scale_fp8 == 0 {
        return Err("remote TileBatch scale_fp8 must be non-zero".to_owned());
    }
    let scale_fp8 = batch.scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8);
    if batch.rects.is_empty() || batch.rects.len() > MAX_BATCH_RECTS {
        return Err(format!(
            "remote TileBatch rect_count {} out of range 1..={MAX_BATCH_RECTS}",
            batch.rects.len()
        ));
    }
    if batch.full_frame
        && !full_frame_rects_cover_surface(
            u32::from(batch.surface_w),
            u32::from(batch.surface_h),
            &batch.rects,
            |r| {
                (
                    u32::from(r.x),
                    u32::from(r.y),
                    u32::from(r.w),
                    u32::from(r.h),
                )
            },
        )
    {
        return Err(format!(
            "remote FULL_FRAME TileBatch rects do not cover full surface {}x{}",
            batch.surface_w, batch.surface_h
        ));
    }

    let mut total_decoded_bytes: usize = 0;
    let mut rects = Vec::with_capacity(batch.rects.len());
    for rect in batch.rects {
        if rect.w == 0 || rect.h == 0 {
            return Err(format!("empty TileRect {}x{}", rect.w, rect.h));
        }
        let end_x = u32::from(rect.x) + u32::from(rect.w);
        let end_y = u32::from(rect.y) + u32::from(rect.h);
        if end_x > u32::from(batch.surface_w) || end_y > u32::from(batch.surface_h) {
            return Err(format!(
                "TileRect ({}, {}, {}x{}) out of surface bounds {}x{}",
                rect.x, rect.y, rect.w, rect.h, batch.surface_w, batch.surface_h
            ));
        }
        let stride = u32::from(rect.w) * 4;
        let expected_len = (stride as usize)
            .checked_mul(usize::from(rect.h))
            .ok_or_else(|| "TileRect decoded byte length overflow".to_owned())?;
        total_decoded_bytes = total_decoded_bytes
            .checked_add(expected_len)
            .ok_or_else(|| "TileBatch decoded byte length overflow".to_owned())?;
        if total_decoded_bytes > MAX_DECODED_FRAME_BYTES {
            return Err(format!(
                "TileBatch total decoded bytes {total_decoded_bytes} exceeds limit {MAX_DECODED_FRAME_BYTES}"
            ));
        }

        let data =
            decode_tile_rect_payload(rect.solid_fill, rect.codec, rect.payload, expected_len)?;

        rects.push(PixelRectUpdate {
            x: u32::from(rect.x),
            y: u32::from(rect.y),
            width: u32::from(rect.w),
            height: u32::from(rect.h),
            stride,
            data,
        });
    }

    Ok(PixelBatch {
        batch_seq: batch.batch_seq,
        surface_gen: batch.surface_gen,
        layer: batch.layer,
        width: u32::from(batch.surface_w),
        height: u32::from(batch.surface_h),
        scale_fp8,
        format: batch.format,
        color_space: batch.color_space,
        premultiplied: batch.premultiplied,
        full_frame: batch.full_frame,
        ack_configure: (batch.layer == 0 && batch.ack_configure != 0)
            .then_some(batch.ack_configure),
        rects,
    })
}

fn decode_tile_rect_payload(
    solid_fill: bool,
    codec: FrameEncoding,
    payload: Vec<u8>,
    expected_len: usize,
) -> Result<Vec<u8>, String> {
    if solid_fill {
        if payload.len() != 4 {
            return Err(format!(
                "SOLID_FILL TileRect payload length {} != 4",
                payload.len()
            ));
        }
        let px: [u8; 4] = [payload[0], payload[1], payload[2], payload[3]];
        let mut out = vec![0u8; expected_len];
        for dst in out.as_chunks_mut::<4>().0 {
            *dst = px;
        }
        return Ok(out);
    }
    match codec {
        FrameEncoding::Raw => {
            if payload.len() != expected_len {
                return Err(format!(
                    "Raw TileRect payload length {} != expected {expected_len}",
                    payload.len()
                ));
            }
            Ok(payload)
        }
        FrameEncoding::Rle4 => decode_rle4(&payload, expected_len),
        FrameEncoding::Deflate => decode_deflate(&payload, expected_len),
    }
}
