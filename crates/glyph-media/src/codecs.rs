//! Zero-dependency loopback & custom-codec implementations of [`MediaEncoder`] / [`MediaDecoder`].
//!
//! - [`RawBgraCodec`] (`CodecId::Raw = 0`): simple uncompressed BGRA loopback codec.
//! - [`CustomFleetCodec`] (`CodecId::CustomFleet(128)` default): genuine IDR + XOR-delta P-frame
//!   RLE4 codec on the reserved custom fleet range (`128..=255`), proving codec swappability,
//!   real inter-frame GOP dependencies, `flush_gop`, and IDR recovery after stall resets.

use super::{
    CodecId, DecodedSurface, EncodedUnit, MediaColorInfo, MediaDecoder, MediaDecoderConfig,
    MediaEncoder, MediaEncoderConfig, MediaFrameInput, UnitFlags,
};

/// Default custom fleet codec ID used by [`CustomFleetCodec`] (`128..=255`).
pub const CUSTOM_FLEET_DEMO_CODEC_ID: u8 = 128;

/// Maximum decoded width/height accepted by software loopback codecs (`glyph_port::MAX_RING_DIM`).
const MAX_CODEC_DIM: u32 = glyph_port::MAX_RING_DIM;
/// Hard ceiling on a decoded BGRA frame allocation (`4096 * 4096 * 4 = 64 MiB`).
const MAX_DECODED_FRAME_BYTES: usize = (MAX_CODEC_DIM as usize) * (MAX_CODEC_DIM as usize) * 4;

const CUSTOM_MODE_FULL_BGRA_RLE4: u8 = 0x01;
const CUSTOM_MODE_DELTA_BGRA_RLE4: u8 = 0x02;
const CUSTOM_MODE_FULL_NV12_RAW: u8 = 0x03;

/// Zero-dependency uncompressed BGRA codec (`CodecId::Raw = 0`).
#[derive(Debug, Default)]
pub struct RawBgraCodec {
    width: u16,
    height: u16,
    force_idr: bool,
    frame_count: u32,
    max_gop_frames: u32,
}

impl RawBgraCodec {
    /// Create a new [`RawBgraCodec`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            force_idr: true,
            frame_count: 0,
            max_gop_frames: 60,
        }
    }
}

impl MediaEncoder for RawBgraCodec {
    fn codec_id(&self) -> CodecId {
        CodecId::Raw
    }

    fn configure(&mut self, cfg: MediaEncoderConfig) -> Result<(), String> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err(format!("invalid encoder size {}x{}", cfg.width, cfg.height));
        }
        self.width = cfg.width;
        self.height = cfg.height;
        self.max_gop_frames = cfg.max_gop_frames.max(1);
        self.force_idr = true;
        self.frame_count = 0;
        Ok(())
    }

    fn reconfigure_bitrate(&mut self, _bitrate_kbps: u32) -> Result<(), String> {
        Ok(())
    }

    fn request_idr(&mut self) {
        self.force_idr = true;
    }

    fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
        let (w, h, pts_us, packed) = pack_bgra_input(frame)?;
        let is_idr = self.force_idr || self.frame_count.is_multiple_of(self.max_gop_frames.max(1));
        self.force_idr = false;
        self.frame_count = self.frame_count.wrapping_add(1);
        let mut payload = Vec::with_capacity(4 + packed.len());
        payload.extend_from_slice(&w.to_le_bytes());
        payload.extend_from_slice(&h.to_le_bytes());
        payload.extend_from_slice(&packed);
        Ok(vec![EncodedUnit {
            codec_id: CodecId::Raw,
            gop_id: 0,
            frame_seq: self.frame_count,
            pts_us,
            flags: if is_idr {
                UnitFlags::IDR
            } else {
                UnitFlags::EMPTY
            },
            payload,
        }])
    }
}

impl MediaDecoder for RawBgraCodec {
    fn codec_id(&self) -> CodecId {
        CodecId::Raw
    }

    fn configure(&mut self, cfg: MediaDecoderConfig) -> Result<(), String> {
        if cfg.codec_id != CodecId::Raw {
            return Err(format!("RawBgraCodec cannot decode {:?}", cfg.codec_id));
        }
        if cfg.width == 0 || cfg.height == 0 {
            return Err(format!("invalid decoder size {}x{}", cfg.width, cfg.height));
        }
        self.width = cfg.width;
        self.height = cfg.height;
        Ok(())
    }

    fn decode(&mut self, unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String> {
        if unit.flags.is_config_only() {
            return Ok(None);
        }
        if unit.codec_id != CodecId::Raw {
            return Err(format!(
                "RawBgraCodec received wrong codec {:?}",
                unit.codec_id
            ));
        }
        if unit.payload.len() < 4 {
            return Err("RawBgraCodec payload truncated".to_owned());
        }
        let w = u32::from(u16::from_le_bytes([unit.payload[0], unit.payload[1]]));
        let h = u32::from(u16::from_le_bytes([unit.payload[2], unit.payload[3]]));
        if w == 0 || h == 0 || w > MAX_CODEC_DIM || h > MAX_CODEC_DIM {
            return Err(format!(
                "RawBgraCodec invalid dimensions {w}x{h} (max {MAX_CODEC_DIM})"
            ));
        }
        let expected = (w as usize)
            .checked_mul(h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "RawBgraCodec frame size overflow".to_owned())?;
        if expected > MAX_DECODED_FRAME_BYTES || unit.payload.len() != 4 + expected {
            return Err(format!(
                "RawBgraCodec payload len {} != expected {}",
                unit.payload.len(),
                4 + expected
            ));
        }
        Ok(Some(DecodedSurface::BgraCpu {
            width: w,
            height: h,
            stride: w * 4,
            premultiplied: false,
            pts_us: unit.pts_us,
            data: unit.payload[4..].to_vec(),
        }))
    }

    fn flush_gop(&mut self) {}
}

/// Custom fleet codec demo (`CodecId::CustomFleet(128..=255)`) implementing real IDR keyframes
/// (RLE4-compressed full BGRA or NV12) and P-frames (RLE4-compressed XOR delta against the
/// previous frame).
///
/// P-frames strictly depend on the prior decoded reference picture: calling `flush_gop()` clears
/// the reference so any orphaned P-frame fails cleanly with a decode error until the next IDR!
#[derive(Debug)]
pub struct CustomFleetCodec {
    codec_id: CodecId,
    width: u16,
    height: u16,
    color_info: MediaColorInfo,
    max_gop_frames: u32,
    bitrate_kbps: u32,
    force_idr: bool,
    frames_in_gop: u32,
    enc_ref: Option<(u16, u16, Vec<u8>)>,
    dec_ref: Option<(u16, u16, Vec<u8>)>,
}

impl CustomFleetCodec {
    /// Create a [`CustomFleetCodec`] on custom codec ID `raw_id` (clamped into `128..=255`).
    #[must_use]
    pub fn new(raw_id: u8) -> Self {
        let clamped = raw_id.max(128);
        Self {
            codec_id: CodecId::CustomFleet(clamped),
            width: 0,
            height: 0,
            color_info: MediaColorInfo::Srgb,
            max_gop_frames: 60,
            bitrate_kbps: 8_000,
            force_idr: true,
            frames_in_gop: 0,
            enc_ref: None,
            dec_ref: None,
        }
    }

    /// Last configured bitrate in kbps (verifies `reconfigure_bitrate`).
    #[must_use]
    pub const fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }
}

impl Default for CustomFleetCodec {
    fn default() -> Self {
        Self::new(CUSTOM_FLEET_DEMO_CODEC_ID)
    }
}

impl MediaEncoder for CustomFleetCodec {
    fn codec_id(&self) -> CodecId {
        self.codec_id
    }

    fn configure(&mut self, cfg: MediaEncoderConfig) -> Result<(), String> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err(format!("invalid encoder size {}x{}", cfg.width, cfg.height));
        }
        self.width = cfg.width;
        self.height = cfg.height;
        self.color_info = cfg.color_info;
        self.max_gop_frames = cfg.max_gop_frames.max(1);
        self.bitrate_kbps = cfg.bitrate_kbps;
        self.force_idr = true;
        self.frames_in_gop = 0;
        self.enc_ref = None;
        Ok(())
    }

    fn reconfigure_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        if bitrate_kbps == 0 {
            return Err("bitrate_kbps must be > 0".to_owned());
        }
        self.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    fn request_idr(&mut self) {
        self.force_idr = true;
    }

    fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
        match frame {
            MediaFrameInput::Nv12Cpu {
                width,
                height,
                y_stride,
                uv_stride,
                color_info,
                pts_us,
                y_plane,
                uv_plane,
            } => {
                let w = usize::from(*width);
                let h = usize::from(*height);
                if w < 2 || h < 2 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
                    return Err(format!("invalid NV12 size {w}x{h}"));
                }
                let ys = *y_stride as usize;
                let uvs = *uv_stride as usize;
                if ys < w || uvs < w || y_plane.len() < ys * h || uv_plane.len() < uvs * (h / 2) {
                    return Err("NV12 plane stride/length invalid".to_owned());
                }
                let mut payload = Vec::with_capacity(6 + w * h + w * (h / 2));
                payload.push(CUSTOM_MODE_FULL_NV12_RAW);
                payload.push(color_info.to_u8());
                payload.extend_from_slice(&width.to_le_bytes());
                payload.extend_from_slice(&height.to_le_bytes());
                for row in 0..h {
                    payload.extend_from_slice(&y_plane[row * ys..row * ys + w]);
                }
                for row in 0..(h / 2) {
                    payload.extend_from_slice(&uv_plane[row * uvs..row * uvs + w]);
                }
                self.force_idr = false;
                self.frames_in_gop = 1;
                Ok(vec![EncodedUnit {
                    codec_id: self.codec_id,
                    gop_id: 0,
                    frame_seq: 0,
                    pts_us: *pts_us,
                    flags: UnitFlags::IDR,
                    payload,
                }])
            }
            MediaFrameInput::BgraCpu { .. } => self.encode_bgra_frame(frame),
            #[cfg(target_os = "macos")]
            MediaFrameInput::CvPixelBuffer { .. } => {
                Err("CustomFleetCodec requires CPU BgraCpu or Nv12Cpu input".to_owned())
            }
            #[cfg(target_os = "linux")]
            MediaFrameInput::DmaBuf(_) => self.encode_bgra_frame(frame),
        }
    }
}

impl CustomFleetCodec {
    fn encode_bgra_frame(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
        let (w, h, pts_us, packed) = pack_bgra_input(frame)?;
        let same_ref_dims = self
            .enc_ref
            .as_ref()
            .is_some_and(|(rw, rh, _)| *rw == w && *rh == h);
        let emit_idr =
            self.force_idr || !same_ref_dims || self.frames_in_gop >= self.max_gop_frames;

        let mut payload = Vec::new();
        let flags = if emit_idr {
            payload.push(CUSTOM_MODE_FULL_BGRA_RLE4);
            payload.extend_from_slice(&w.to_le_bytes());
            payload.extend_from_slice(&h.to_le_bytes());
            rle4_encode(&packed, &mut payload);
            self.force_idr = false;
            self.frames_in_gop = 1;
            UnitFlags::IDR
        } else {
            let (_, _, prev) = self.enc_ref.as_ref().expect("checked same_ref_dims");
            let xor_buf: Vec<u8> = packed
                .iter()
                .zip(prev.iter())
                .map(|(&a, &b)| a ^ b)
                .collect();
            payload.push(CUSTOM_MODE_DELTA_BGRA_RLE4);
            payload.extend_from_slice(&w.to_le_bytes());
            payload.extend_from_slice(&h.to_le_bytes());
            rle4_encode(&xor_buf, &mut payload);
            self.frames_in_gop = self.frames_in_gop.saturating_add(1);
            UnitFlags::EMPTY
        };
        self.enc_ref = Some((w, h, packed));
        Ok(vec![EncodedUnit {
            codec_id: self.codec_id,
            gop_id: 0,
            frame_seq: 0,
            pts_us,
            flags,
            payload,
        }])
    }
}

impl MediaDecoder for CustomFleetCodec {
    fn codec_id(&self) -> CodecId {
        self.codec_id
    }

    fn configure(&mut self, cfg: MediaDecoderConfig) -> Result<(), String> {
        if cfg.codec_id != self.codec_id {
            return Err(format!(
                "CustomFleetCodec({:?}) cannot decode {:?}",
                self.codec_id, cfg.codec_id
            ));
        }
        self.width = cfg.width;
        self.height = cfg.height;
        self.color_info = cfg.color_info;
        self.dec_ref = None;
        Ok(())
    }

    fn decode(&mut self, unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String> {
        if unit.flags.is_config_only() {
            return Ok(None);
        }
        if unit.codec_id != self.codec_id {
            return Err(format!(
                "CustomFleetCodec expected {:?}, got {:?}",
                self.codec_id, unit.codec_id
            ));
        }
        if unit.payload.len() < 5 {
            return Err("CustomFleetCodec payload truncated".to_owned());
        }
        let mode = unit.payload[0];
        match mode {
            CUSTOM_MODE_FULL_NV12_RAW => {
                if unit.payload.len() < 6 {
                    return Err("CustomFleetCodec NV12 payload truncated".to_owned());
                }
                let color_info = MediaColorInfo::from_u8(unit.payload[1]);
                let w = u32::from(u16::from_le_bytes([unit.payload[2], unit.payload[3]]));
                let h = u32::from(u16::from_le_bytes([unit.payload[4], unit.payload[5]]));
                if w < 2
                    || h < 2
                    || !w.is_multiple_of(2)
                    || !h.is_multiple_of(2)
                    || w > MAX_CODEC_DIM
                    || h > MAX_CODEC_DIM
                {
                    return Err(format!(
                        "CustomFleetCodec invalid NV12 dimensions {w}x{h} (must be even 2..={MAX_CODEC_DIM})"
                    ));
                }
                let y_len = (w as usize) * (h as usize);
                let uv_len = (w as usize) * ((h as usize) / 2);
                if unit.payload.len() != 6 + y_len + uv_len {
                    return Err("CustomFleetCodec NV12 plane length mismatch".to_owned());
                }
                let y_plane = unit.payload[6..6 + y_len].to_vec();
                let uv_plane = unit.payload[6 + y_len..].to_vec();
                Ok(Some(DecodedSurface::Nv12Cpu {
                    width: w,
                    height: h,
                    y_stride: w,
                    uv_stride: w,
                    color_info,
                    pts_us: unit.pts_us,
                    y_plane,
                    uv_plane,
                }))
            }
            CUSTOM_MODE_FULL_BGRA_RLE4 => {
                let w = u16::from_le_bytes([unit.payload[1], unit.payload[2]]);
                let h = u16::from_le_bytes([unit.payload[3], unit.payload[4]]);
                if w == 0 || h == 0 || u32::from(w) > MAX_CODEC_DIM || u32::from(h) > MAX_CODEC_DIM
                {
                    return Err(format!(
                        "CustomFleetCodec invalid BGRA dimensions {w}x{h} (max {MAX_CODEC_DIM})"
                    ));
                }
                let expected = usize::from(w)
                    .checked_mul(usize::from(h))
                    .and_then(|px| px.checked_mul(4))
                    .ok_or_else(|| "CustomFleetCodec frame size overflow".to_owned())?;
                let pixels = rle4_decode(&unit.payload[5..], expected)?;
                self.dec_ref = Some((w, h, pixels.clone()));
                Ok(Some(DecodedSurface::BgraCpu {
                    width: u32::from(w),
                    height: u32::from(h),
                    stride: u32::from(w) * 4,
                    premultiplied: false,
                    pts_us: unit.pts_us,
                    data: pixels,
                }))
            }
            CUSTOM_MODE_DELTA_BGRA_RLE4 => {
                let w = u16::from_le_bytes([unit.payload[1], unit.payload[2]]);
                let h = u16::from_le_bytes([unit.payload[3], unit.payload[4]]);
                if w == 0 || h == 0 || u32::from(w) > MAX_CODEC_DIM || u32::from(h) > MAX_CODEC_DIM
                {
                    return Err(format!(
                        "CustomFleetCodec invalid delta dimensions {w}x{h} (max {MAX_CODEC_DIM})"
                    ));
                }
                let Some((rw, rh, prev)) = self.dec_ref.as_mut() else {
                    return Err(
                        "P-frame arrived without active IDR reference (flush/loss)".to_owned()
                    );
                };
                if *rw != w || *rh != h {
                    return Err(format!(
                        "P-frame dims {w}x{h} do not match IDR reference {rw}x{rh}"
                    ));
                }
                let expected = usize::from(w)
                    .checked_mul(usize::from(h))
                    .and_then(|px| px.checked_mul(4))
                    .ok_or_else(|| "CustomFleetCodec delta size overflow".to_owned())?;
                let xor_diff = rle4_decode(&unit.payload[5..], expected)?;
                for (dst, &d) in prev.iter_mut().zip(xor_diff.iter()) {
                    *dst ^= d;
                }
                Ok(Some(DecodedSurface::BgraCpu {
                    width: u32::from(w),
                    height: u32::from(h),
                    stride: u32::from(w) * 4,
                    premultiplied: false,
                    pts_us: unit.pts_us,
                    data: prev.clone(),
                }))
            }
            other => Err(format!("unknown CustomFleetCodec frame mode 0x{other:02x}")),
        }
    }

    fn flush_gop(&mut self) {
        self.dec_ref = None;
    }
}

fn pack_bgra_input(frame: &MediaFrameInput) -> Result<(u16, u16, u64, Vec<u8>), String> {
    match frame {
        MediaFrameInput::BgraCpu {
            width,
            height,
            stride,
            pts_us,
            data,
        } => {
            let w = usize::from(*width);
            let h = usize::from(*height);
            if w == 0 || h == 0 {
                return Err(format!("empty frame {w}x{h}"));
            }
            let row_bytes = w * 4;
            let stride = *stride as usize;
            if stride < row_bytes {
                return Err(format!("stride {stride} < width*4 ({row_bytes})"));
            }
            let needed = stride
                .checked_mul(h)
                .ok_or_else(|| "frame stride overflow".to_owned())?;
            if data.len() < needed {
                return Err(format!("frame data {} < needed {needed}", data.len()));
            }
            if stride == row_bytes && data.len() == row_bytes * h {
                Ok((*width, *height, *pts_us, data.clone()))
            } else {
                let mut packed = Vec::with_capacity(row_bytes * h);
                for r in 0..h {
                    packed.extend_from_slice(&data[r * stride..r * stride + row_bytes]);
                }
                Ok((*width, *height, *pts_us, packed))
            }
        }
        MediaFrameInput::Nv12Cpu { .. } => {
            Err("BGRA codec requires MediaFrameInput::BgraCpu".to_owned())
        }
        #[cfg(target_os = "macos")]
        MediaFrameInput::CvPixelBuffer { .. } => {
            Err("BGRA codec requires MediaFrameInput::BgraCpu".to_owned())
        }
        #[cfg(target_os = "linux")]
        MediaFrameInput::DmaBuf(dmabuf) => {
            let packed = crate::linux_cuda::readback_dmabuf_to_bgra(dmabuf)?;
            Ok((dmabuf.width, dmabuf.height, dmabuf.pts_us, packed))
        }
    }
}

fn rle4_encode(pixels: &[u8], out: &mut Vec<u8>) {
    debug_assert!(pixels.len().is_multiple_of(4));
    let mut i = 0;
    while i < pixels.len() {
        let px = &pixels[i..i + 4];
        let mut run = 1u16;
        while i + usize::from(run) * 4 < pixels.len() && run < u16::MAX {
            let off = i + usize::from(run) * 4;
            if &pixels[off..off + 4] == px {
                run += 1;
            } else {
                break;
            }
        }
        out.extend_from_slice(&run.to_le_bytes());
        out.extend_from_slice(px);
        i += usize::from(run) * 4;
    }
}

fn rle4_decode(src: &[u8], expected_bytes: usize) -> Result<Vec<u8>, String> {
    if expected_bytes == 0 || expected_bytes > MAX_DECODED_FRAME_BYTES {
        return Err(format!(
            "RLE4 expected size {expected_bytes} out of bounds (1..={MAX_DECODED_FRAME_BYTES})"
        ));
    }
    if !src.len().is_multiple_of(6) {
        return Err(format!(
            "RLE4 stream length {} not a multiple of 6",
            src.len()
        ));
    }
    // Pre-validate total decoded byte count BEFORE allocating so crafted tiny payloads cannot
    // trigger multi-gigabyte allocations.
    let mut total: usize = 0;
    for chunk in src.as_chunks::<6>().0 {
        let run = usize::from(u16::from_le_bytes([chunk[0], chunk[1]]));
        if run == 0 {
            return Err("RLE4 zero-length run".to_owned());
        }
        let add = run
            .checked_mul(4)
            .ok_or_else(|| "RLE4 run overflow".to_owned())?;
        total = total
            .checked_add(add)
            .ok_or_else(|| "RLE4 decoded size overflow".to_owned())?;
        if total > expected_bytes {
            return Err("RLE4 decoded output exceeds frame size".to_owned());
        }
    }
    if total != expected_bytes {
        return Err(format!(
            "RLE4 decoded {total} bytes, expected {expected_bytes}"
        ));
    }
    let mut out = Vec::with_capacity(expected_bytes);
    for chunk in src.as_chunks::<6>().0 {
        let run = usize::from(u16::from_le_bytes([chunk[0], chunk[1]]));
        for _ in 0..run {
            out.extend_from_slice(&chunk[2..6]);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codecs_reject_oom_bombs_and_invalid_dimensions_without_allocating() {
        let mut custom = CustomFleetCodec::default();
        // 11-byte crafted payload claiming 65535x65535 (~17.2 GiB) must fail cleanly in O(1).
        let mut bomb = vec![CUSTOM_MODE_FULL_BGRA_RLE4];
        bomb.extend_from_slice(&u16::MAX.to_le_bytes());
        bomb.extend_from_slice(&u16::MAX.to_le_bytes());
        bomb.extend_from_slice(&[1, 0, 255, 0, 0, 255]); // 1-pixel RLE run
        let unit = EncodedUnit {
            codec_id: CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID),
            gop_id: 1,
            frame_seq: 1,
            pts_us: 0,
            flags: UnitFlags::IDR,
            payload: bomb,
        };
        assert!(custom.decode(&unit).is_err());

        // Valid-dim 4096x4096 with short RLE payload must fail pre-validation BEFORE allocating 64 MiB.
        let mut short_4k = vec![CUSTOM_MODE_FULL_BGRA_RLE4];
        short_4k.extend_from_slice(&4096u16.to_le_bytes());
        short_4k.extend_from_slice(&4096u16.to_le_bytes());
        short_4k.extend_from_slice(&[1, 0, 0, 0, 0, 255]);
        assert!(custom
            .decode(&EncodedUnit {
                payload: short_4k,
                ..unit.clone()
            })
            .is_err());

        // Odd NV12 dimensions must be rejected cleanly.
        let mut odd_nv12 = vec![
            CUSTOM_MODE_FULL_NV12_RAW,
            MediaColorInfo::Bt709Limited.to_u8(),
        ];
        odd_nv12.extend_from_slice(&3u16.to_le_bytes());
        odd_nv12.extend_from_slice(&2u16.to_le_bytes());
        odd_nv12.extend_from_slice(&[0u8; 9]);
        assert!(custom
            .decode(&EncodedUnit {
                payload: odd_nv12,
                ..unit
            })
            .is_err());

        // RawBgraCodec rejects 0x0 and > MAX_RING_DIM.
        let mut raw = RawBgraCodec::new();
        let mut raw_zero = Vec::new();
        raw_zero.extend_from_slice(&0u16.to_le_bytes());
        raw_zero.extend_from_slice(&0u16.to_le_bytes());
        assert!(raw
            .decode(&EncodedUnit {
                codec_id: CodecId::Raw,
                gop_id: 1,
                frame_seq: 1,
                pts_us: 0,
                flags: UnitFlags::IDR,
                payload: raw_zero,
            })
            .is_err());
    }
}
