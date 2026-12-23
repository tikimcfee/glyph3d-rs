//! Cross-platform H.264 / HEVC Annex-B <-> AVCC/HVCC bitstream utilities and `VideoToolbox`
//! session configuration shared by the macOS native `VideoToolbox` backend and cross-platform
//! unit tests.

use super::CodecId;

/// `kCVPixelFormatType_32BGRA` (`'BGRA'`) — zero-shader-change Stage `IOSurface` format.
pub const CV_PIXEL_FORMAT_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");
/// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange` (`'420v'`) — 2-plane NV12 limited range.
pub const CV_PIXEL_FORMAT_420V: u32 = u32::from_be_bytes(*b"420v");
/// `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (`'420f'`) — 2-plane NV12 full range.
pub const CV_PIXEL_FORMAT_420F: u32 = u32::from_be_bytes(*b"420f");

/// Default `IOSurface` / `CVPixelBuffer` ring depth for low-latency Stage sampling (1 displayed +
/// 1 decoding + 1 retiring on `on_submitted_work_done`).
pub const DEFAULT_IOSURFACE_POOL_SLOTS: usize = 3;

/// Low-latency `VideoToolbox` session policy shared between encoder and decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoToolboxPolicy {
    /// Output pixel format for `VTDecompressionSession` (`CV_PIXEL_FORMAT_32BGRA` default).
    pub pixel_format: u32,
    /// Number of retained `IOSurface` slots in the decode pool (`>= 3`).
    pub pool_slots: usize,
    /// `kVTCompressionPropertyKey_RealTime = kCFBooleanTrue`.
    pub real_time: bool,
    /// `kVTCompressionPropertyKey_AllowFrameReordering = kCFBooleanFalse` (strictly 0 B-frames).
    pub allow_frame_reordering: bool,
}

impl Default for VideoToolboxPolicy {
    fn default() -> Self {
        Self {
            pixel_format: CV_PIXEL_FORMAT_32BGRA,
            pool_slots: DEFAULT_IOSURFACE_POOL_SLOTS,
            real_time: true,
            allow_frame_reordering: false,
        }
    }
}

/// Split an Annex-B bitstream (`00 00 01` or `00 00 00 01` start codes) into raw NALU slices.
#[must_use]
pub fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let mut i = 0usize;
    let mut nalu_start: Option<usize> = None;

    while i < data.len() {
        let sc_len = if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if i + 3 <= data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(start) = nalu_start {
                if start < i {
                    nalus.push(&data[start..i]);
                }
            }
            i += sc_len;
            nalu_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nalu_start {
        if start < data.len() {
            nalus.push(&data[start..]);
        }
    }
    nalus
}

/// Convert an Annex-B bitstream into 4-byte big-endian length-prefixed AVCC/HVCC framing
/// (required by Apple `CMBlockBuffer` / `VTDecompressionSession`).
///
/// Parameter-set NALUs (H.264 SPS/PPS, HEVC VPS/SPS/PPS) can optionally be stripped when
/// `strip_param_sets == true` (since `CMFormatDescription` carries them out-of-band).
#[must_use]
pub fn annex_b_to_avcc(annex_b: &[u8], codec: CodecId, strip_param_sets: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(annex_b.len());
    for nalu in split_annex_b_nalus(annex_b) {
        if nalu.is_empty() {
            continue;
        }
        if strip_param_sets && is_parameter_set_nalu(codec, nalu) {
            continue;
        }
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

/// Convert 4-byte big-endian length-prefixed AVCC/HVCC NALUs (emitted by Apple
/// `VTCompressionSession`) into Annex-B (`00 00 00 01`) framing, prepending `param_sets`
/// whenever `prepend_params` is `true` (every IDR so NVDEC/Vulkan/VideoToolbox self-bootstrap).
///
/// # Errors
/// Returns an error if a length prefix overruns `avcc`.
pub fn avcc_to_annex_b(
    avcc: &[u8],
    param_sets: &[&[u8]],
    prepend_params: bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(avcc.len() + 64);
    if prepend_params {
        for ps in param_sets {
            if !ps.is_empty() {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(ps);
            }
        }
    }
    let mut pos = 0usize;
    while pos < avcc.len() {
        if pos + 4 > avcc.len() {
            return Err("truncated AVCC/HVCC NALU length prefix".to_owned());
        }
        let nalu_len = u32::from_be_bytes(avcc[pos..pos + 4].try_into().expect("4 bytes")) as usize;
        pos += 4;
        if pos.checked_add(nalu_len).is_none_or(|end| end > avcc.len()) {
            return Err(format!(
                "AVCC/HVCC NALU length {nalu_len} exceeds remaining {} bytes",
                avcc.len() - pos
            ));
        }
        if nalu_len > 0 {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&avcc[pos..pos + nalu_len]);
        }
        pos += nalu_len;
    }
    Ok(out)
}

/// Return whether `nalu` is a parameter set (H.264 SPS=7/PPS=8; HEVC VPS=32/SPS=33/PPS=34).
#[must_use]
pub fn is_parameter_set_nalu(codec: CodecId, nalu: &[u8]) -> bool {
    if nalu.is_empty() {
        return false;
    }
    match codec {
        CodecId::H264AnnexB => matches!(nalu[0] & 0x1F, 7 | 8),
        CodecId::HevcAnnexB => matches!((nalu[0] >> 1) & 0x3F, 32..=34),
        _ => false,
    }
}

/// Scan all 4-byte length-prefixed AVCC/HVCC NALUs to detect whether any NALU is an IDR keyframe
/// (handles AUD, SEI, or parameter-set NALUs preceding the IDR slice).
#[must_use]
pub fn avcc_contains_idr(codec: CodecId, avcc: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos + 4 <= avcc.len() {
        let nalu_len = u32::from_be_bytes(avcc[pos..pos + 4].try_into().expect("4 bytes")) as usize;
        pos += 4;
        if pos.checked_add(nalu_len).is_none_or(|end| end > avcc.len()) {
            return false;
        }
        if nalu_len > 0 {
            let hdr = avcc[pos];
            let is_idr = match codec {
                CodecId::H264AnnexB => (hdr & 0x1F) == 5,
                CodecId::HevcAnnexB => matches!((hdr >> 1) & 0x3F, 19..=21),
                _ => false,
            };
            if is_idr {
                return true;
            }
        }
        pos += nalu_len;
    }
    false
}

/// Extract parameter-set NALUs from an Annex-B IDR unit for `CMVideoFormatDescription` creation.
#[must_use]
pub fn extract_parameter_sets(codec: CodecId, annex_b: &[u8]) -> Vec<&[u8]> {
    split_annex_b_nalus(annex_b)
        .into_iter()
        .filter(|n| is_parameter_set_nalu(codec, n))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_avcc_roundtrip_and_hevc_parameter_set_extraction() {
        // Synthetic HEVC VPS (type 32 -> 0x40), SPS (33 -> 0x42), PPS (34 -> 0x44), IDR (19 -> 0x26).
        let vps = [0x40u8, 0x01, 0x0C, 0x01];
        let sps = [0x42u8, 0x01, 0x01, 0x60, 0x00];
        let pps = [0x44u8, 0x01, 0xC1, 0x73];
        let idr = [0x26u8, 0x01, 0xAF, 0xDE, 0xAD, 0xBE, 0xEF];

        let mut annex_b = Vec::new();
        for nalu in [&vps[..], &sps[..], &pps[..], &idr[..]] {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nalu);
        }

        let params = extract_parameter_sets(CodecId::HevcAnnexB, &annex_b);
        assert_eq!(params, vec![&vps[..], &sps[..], &pps[..]]);

        let avcc_slice_only = annex_b_to_avcc(&annex_b, CodecId::HevcAnnexB, true);
        assert_eq!(avcc_slice_only.len(), 4 + idr.len());

        let rebuilt = avcc_to_annex_b(&avcc_slice_only, &params, true).expect("rebuilt");
        assert_eq!(rebuilt, annex_b);

        let policy = VideoToolboxPolicy::default();
        assert_eq!(policy.pixel_format, CV_PIXEL_FORMAT_32BGRA);
        assert_eq!(policy.pool_slots, 3);
        assert!(policy.real_time);
        assert!(!policy.allow_frame_reordering);

        // AUD + SEI preceding an IDR NALU must still be detected as IDR; non-IDR must not.
        let aud_hevc = [0x46u8, 0x01, 0x10]; // type 35 (AUD)
        let sei_hevc = [0x4Eu8, 0x01, 0x05, 0x00]; // type 39 (PREFIX_SEI)
        let trail_hevc = [0x02u8, 0x01, 0x99]; // type 1 (TRAIL_R)
        let mut with_prefix = Vec::new();
        for n in [&aud_hevc[..], &sei_hevc[..], &idr[..]] {
            with_prefix.extend_from_slice(&(n.len() as u32).to_be_bytes());
            with_prefix.extend_from_slice(n);
        }
        assert!(avcc_contains_idr(CodecId::HevcAnnexB, &with_prefix));

        let mut non_idr = Vec::new();
        for n in [&aud_hevc[..], &trail_hevc[..]] {
            non_idr.extend_from_slice(&(n.len() as u32).to_be_bytes());
            non_idr.extend_from_slice(n);
        }
        assert!(!avcc_contains_idr(CodecId::HevcAnnexB, &non_idr));
    }
}
