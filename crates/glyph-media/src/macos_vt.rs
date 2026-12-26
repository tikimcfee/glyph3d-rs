//! Native macOS `VideoToolbox` [`MediaEncoder`] & [`MediaDecoder`] backend (`#[cfg(target_os = "macos")]`).
//!
//! Uses Apple's hardware Media Engine via direct `VideoToolbox` / `CoreMedia` / `CoreVideo` /
//! `CoreFoundation` / `IOSurface` FFI (`+0` Cargo crates):
//! - **Encoder (`VTCompressionSession`):** `RealTime = true`, `AllowFrameReordering = false`
//!   (0 B-frames), dynamic bitrate via `VTSessionSetProperty`, force-IDR via per-frame
//!   `kVTEncodeFrameOptionKey_ForceKeyFrame`, and Annex-B output with VPS/SPS/PPS prepended to
//!   every IDR (`vt_common::avcc_to_annex_b`).
//! - **Decoder (`VTDecompressionSession`):** decodes Annex-B H.264/HEVC directly into
//!   `IOSurface`-backed `kCVPixelFormatType_32BGRA` (or 2-plane NV12 `'420v'`) `CVPixelBuffer`s
//!   bounded to a 3-slot pool (`SurfaceSlotPool`), retaining each `CVPixelBufferRef` inside a
//!   [`SurfaceLease`] so `CVPixelBufferRelease` runs strictly AFTER Stage's GPU fence
//!   (`queue.on_submitted_work_done`, `I12`).

use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;

use glyph_port::{GpuSurfaceHandle, PixelFormat};

use super::lease::SurfaceLease;
use super::vt_common::{
    annex_b_to_avcc, avcc_contains_idr, avcc_to_annex_b, extract_parameter_sets,
    VideoToolboxPolicy, CV_PIXEL_FORMAT_32BGRA, CV_PIXEL_FORMAT_420F, CV_PIXEL_FORMAT_420V,
};
use super::{
    CodecId, DecodedSurface, EncodedUnit, MediaDecoder, MediaDecoderConfig, MediaEncoder,
    MediaEncoderConfig, MediaFrameInput, UnitFlags,
};

type OSStatus = i32;
type CFIndex = isize;
type FourCharCode = u32;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFStringRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFNumberRef = *const c_void;
type CVPixelBufferRef = *mut c_void;
type CVImageBufferRef = *mut c_void;
type IOSurfaceRefRaw = *mut c_void;
type CMVideoFormatDescriptionRef = *const c_void;
type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type VTCompressionSessionRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;

const K_CM_VIDEO_CODEC_TYPE_H264: FourCharCode = u32::from_be_bytes(*b"avc1");
const K_CM_VIDEO_CODEC_TYPE_HEVC: FourCharCode = u32::from_be_bytes(*b"hvc1");
const K_CF_NUMBER_SINT32_TYPE: CFIndex = 3;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    const INVALID: Self = Self {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };

    const fn from_micros(us: u64) -> Self {
        Self {
            value: us as i64,
            timescale: 1_000_000,
            flags: 1, // kCMTimeFlags_Valid
            epoch: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CMSampleTimingInfo {
    duration: CMTime,
    presentation_time_stamp: CMTime,
    decode_time_stamp: CMTime,
}

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    decompression_output_callback: extern "C" fn(
        decompression_output_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: OSStatus,
        info_flags: u32,
        image_buffer: CVImageBufferRef,
        presentation_time_stamp: CMTime,
        presentation_duration: CMTime,
    ),
    decompression_output_ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFAllocatorNull: CFAllocatorRef;
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(cf: CFTypeRef);
    fn CFDictionaryCreateMutable(
        allocator: CFAllocatorRef,
        capacity: CFIndex,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(
        the_dict: CFMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: CFIndex,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    static kCVPixelBufferMetalCompatibilityKey: CFStringRef;

    fn CVPixelBufferCreate(
        allocator: CFAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: FourCharCode,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> OSStatus;
    fn CVPixelBufferRetain(buf: CVPixelBufferRef) -> CVPixelBufferRef;
    fn CVPixelBufferRelease(buf: CVPixelBufferRef);
    fn CVPixelBufferLockBaseAddress(buf: CVPixelBufferRef, lock_flags: u64) -> OSStatus;
    fn CVPixelBufferUnlockBaseAddress(buf: CVPixelBufferRef, unlock_flags: u64) -> OSStatus;
    fn CVPixelBufferGetBaseAddress(buf: CVPixelBufferRef) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(buf: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(buf: CVPixelBufferRef, plane_index: usize)
        -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(buf: CVPixelBufferRef, plane_index: usize) -> usize;
    fn CVPixelBufferGetIOSurface(buf: CVPixelBufferRef) -> IOSurfaceRefRaw;
}

#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    fn IOSurfaceGetID(buffer: IOSurfaceRefRaw) -> u32;
    fn IOSurfaceGetWidth(buffer: IOSurfaceRefRaw) -> usize;
    fn IOSurfaceGetHeight(buffer: IOSurfaceRefRaw) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: CFDictionaryRef,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMVideoFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        video_desc: CMVideoFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMBlockBufferGetDataLength(the_buffer: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        the_source_buffer: CMBlockBufferRef,
        offset_to_data: usize,
        data_length: usize,
        destination: *mut c_void,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMVideoFormatDescriptionRef,
        num_samples: CFIndex,
        num_sample_timing_entries: CFIndex,
        sample_timing_array: *const c_void,
        num_sample_size_entries: CFIndex,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMVideoFormatDescriptionRef;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
    static kVTDecompressionPropertyKey_RealTime: CFStringRef;

    fn VTSessionSetProperty(
        session: *mut c_void,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef,
        width: i32,
        height: i32,
        codec_type: FourCharCode,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFAllocatorRef,
        output_callback: extern "C" fn(
            output_callback_ref_con: *mut c_void,
            source_frame_ref_con: *mut c_void,
            status: OSStatus,
            info_flags: u32,
            sample_buffer: CMSampleBufferRef,
        ),
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVImageBufferRef,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        complete_until_pts: CMTime,
    ) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);

    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMVideoFormatDescriptionRef,
        video_decoder_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionWaitForAsynchronousFrames(
        session: VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

fn codec_fourcc(codec: CodecId) -> Result<FourCharCode, String> {
    match codec {
        CodecId::H264AnnexB => Ok(K_CM_VIDEO_CODEC_TYPE_H264),
        CodecId::HevcAnnexB => Ok(K_CM_VIDEO_CODEC_TYPE_HEVC),
        other => Err(format!(
            "VideoToolbox supports H264AnnexB/HevcAnnexB, not {other:?}"
        )),
    }
}

struct EncoderCallbackState {
    codec: CodecId,
    units: Mutex<Vec<EncodedUnit>>,
    frame_seq: Mutex<u32>,
}

extern "C" fn vt_encode_output_cb(
    ref_con: *mut c_void,
    _source_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    sample_buffer: CMSampleBufferRef,
) {
    if status != 0 || ref_con.is_null() || sample_buffer.is_null() {
        return;
    }
    // SAFETY: `ref_con` points to the live `Box<EncoderCallbackState>` owned by `VideoToolboxEncoder`
    // while the compression session is active and drained before drop.
    let state = unsafe { &*(ref_con as *const EncoderCallbackState) };
    // SAFETY: `sample_buffer` is a valid CMSampleBuffer delivered by VideoToolbox for this callback.
    let block = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if block.is_null() {
        return;
    }
    // Always copy via `CMBlockBufferCopyDataBytes` so non-contiguous CMBlockBuffers never cause
    // out-of-bounds reads across discontiguous memory ranges.
    // SAFETY: querying total byte length of valid `CMBlockBuffer`.
    let total_len = unsafe { CMBlockBufferGetDataLength(block) };
    if total_len == 0 {
        return;
    }
    let mut avcc = vec![0u8; total_len];
    // SAFETY: `avcc` has `total_len` writable bytes matching `CMBlockBufferGetDataLength(block)`.
    let rc = unsafe { CMBlockBufferCopyDataBytes(block, 0, total_len, avcc.as_mut_ptr().cast()) };
    if rc != 0 {
        return;
    }

    // Extract parameter sets from the format description to prepend on keyframes.
    let mut param_vecs: Vec<Vec<u8>> = Vec::new();
    // SAFETY: valid sample buffer.
    let fmt = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
    if !fmt.is_null() {
        let mut count: usize = 0;
        // SAFETY: querying parameter set count.
        let count_rc = unsafe {
            match state.codec {
                CodecId::H264AnnexB => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut count,
                    ptr::null_mut(),
                ),
                CodecId::HevcAnnexB => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    fmt,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut count,
                    ptr::null_mut(),
                ),
                _ => -1,
            }
        };
        if count_rc == 0 {
            for idx in 0..count {
                let mut ps_ptr: *const u8 = ptr::null();
                let mut ps_len: usize = 0;
                // SAFETY: querying `idx < count` parameter set.
                let ok = unsafe {
                    match state.codec {
                        CodecId::H264AnnexB => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                            fmt,
                            idx,
                            &mut ps_ptr,
                            &mut ps_len,
                            ptr::null_mut(),
                            ptr::null_mut(),
                        ),
                        CodecId::HevcAnnexB => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                            fmt,
                            idx,
                            &mut ps_ptr,
                            &mut ps_len,
                            ptr::null_mut(),
                            ptr::null_mut(),
                        ),
                        _ => -1,
                    }
                };
                if ok == 0 && !ps_ptr.is_null() && ps_len > 0 {
                    // SAFETY: parameter set bytes remain valid for the duration of this callback.
                    let slice = unsafe { std::slice::from_raw_parts(ps_ptr, ps_len) };
                    param_vecs.push(slice.to_vec());
                }
            }
        }
    }
    let param_refs: Vec<&[u8]> = param_vecs.iter().map(Vec::as_slice).collect();
    // Scan every AVCC/HVCC NALU (handles AUD/SEI preceding IDR) and prepend parameter sets on IDRs.
    let is_idr = avcc_contains_idr(state.codec, &avcc);
    if let Ok(annex_b) = avcc_to_annex_b(&avcc, &param_refs, is_idr) {
        let mut seq_guard = state.frame_seq.lock().unwrap_or_else(|e| e.into_inner());
        *seq_guard = seq_guard.wrapping_add(1);
        let seq = *seq_guard;
        drop(seq_guard);
        let mut units = state.units.lock().unwrap_or_else(|e| e.into_inner());
        units.push(EncodedUnit {
            codec_id: state.codec,
            gop_id: 0,
            frame_seq: seq,
            pts_us: 0,
            flags: if is_idr {
                UnitFlags::IDR
            } else {
                UnitFlags::EMPTY
            },
            payload: annex_b,
        });
    }
}

/// Native macOS `VTCompressionSession` encoder (`RealTime = true`, 0 B-frames, Annex-B output).
pub struct VideoToolboxEncoder {
    codec: CodecId,
    policy: VideoToolboxPolicy,
    session: VTCompressionSessionRef,
    cb_state: Option<Box<EncoderCallbackState>>,
    force_idr: bool,
}

// SAFETY: `VTCompressionSessionRef` is owned exclusively by `VideoToolboxEncoder` and mutated
// only through `&mut self`.
unsafe impl Send for VideoToolboxEncoder {}

impl VideoToolboxEncoder {
    /// Construct an unconfigured `VideoToolboxEncoder` for `H264AnnexB` or `HevcAnnexB`.
    pub fn new(codec: CodecId, policy: VideoToolboxPolicy) -> Result<Self, String> {
        let _ = codec_fourcc(codec)?;
        Ok(Self {
            codec,
            policy,
            session: ptr::null_mut(),
            cb_state: None,
            force_idr: true,
        })
    }

    fn teardown(&mut self) {
        if !self.session.is_null() {
            // SAFETY: invalidating and releasing our owned compression session before dropping `cb_state`.
            unsafe {
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast());
            }
            self.session = ptr::null_mut();
        }
        self.cb_state = None;
    }
}

impl Drop for VideoToolboxEncoder {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl MediaEncoder for VideoToolboxEncoder {
    fn codec_id(&self) -> CodecId {
        self.codec
    }

    fn configure(&mut self, cfg: MediaEncoderConfig) -> Result<(), String> {
        let fourcc = codec_fourcc(cfg.codec_id)?;
        self.teardown();
        self.codec = cfg.codec_id;
        let state = Box::new(EncoderCallbackState {
            codec: cfg.codec_id,
            units: Mutex::new(Vec::new()),
            frame_seq: Mutex::new(0),
        });
        let state_ptr = (&*state as *const EncoderCallbackState)
            .cast_mut()
            .cast::<c_void>();
        let mut session: VTCompressionSessionRef = ptr::null_mut();
        // SAFETY: creating a new `VTCompressionSession` with valid callback pointer kept alive by `self.cb_state`.
        let status = unsafe {
            VTCompressionSessionCreate(
                kCFAllocatorDefault,
                i32::from(cfg.width),
                i32::from(cfg.height),
                fourcc,
                ptr::null(),
                ptr::null(),
                kCFAllocatorDefault,
                vt_encode_output_cb,
                state_ptr,
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            return Err(format!(
                "VTCompressionSessionCreate failed (OSStatus {status})"
            ));
        }
        // SAFETY: configuring RealTime = true, AllowFrameReordering = false (0 B-frames), and GOP size.
        unsafe {
            let rt = if self.policy.real_time {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            };
            let reorder = if self.policy.allow_frame_reordering {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            };
            let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, rt);
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                reorder,
            );
            let gop_i32 = cfg.max_gop_frames.clamp(1, i32::MAX as u32) as i32;
            let gop_num = CFNumberCreate(
                kCFAllocatorDefault,
                K_CF_NUMBER_SINT32_TYPE,
                (&gop_i32 as *const i32).cast(),
            );
            if !gop_num.is_null() {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_MaxKeyFrameInterval,
                    gop_num,
                );
                CFRelease(gop_num);
            }
            let _ = VTCompressionSessionPrepareToEncodeFrames(session);
        }
        self.session = session;
        self.cb_state = Some(state);
        self.force_idr = true;
        if cfg.bitrate_kbps > 0 {
            self.reconfigure_bitrate(cfg.bitrate_kbps)?;
        }
        Ok(())
    }

    fn reconfigure_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        if self.session.is_null() {
            return Err("VideoToolboxEncoder not configured".to_owned());
        }
        let bps = bitrate_kbps.saturating_mul(1000).min(i32::MAX as u32) as i32;
        // SAFETY: setting `kVTCompressionPropertyKey_AverageBitRate` on live compression session.
        let status = unsafe {
            let num = CFNumberCreate(
                kCFAllocatorDefault,
                K_CF_NUMBER_SINT32_TYPE,
                (&bps as *const i32).cast(),
            );
            if num.is_null() {
                return Err("CFNumberCreate failed for bitrate".to_owned());
            }
            let rc =
                VTSessionSetProperty(self.session, kVTCompressionPropertyKey_AverageBitRate, num);
            CFRelease(num);
            rc
        };
        if status != 0 {
            return Err(format!(
                "VTSessionSetProperty(AverageBitRate) failed (OSStatus {status})"
            ));
        }
        Ok(())
    }

    fn request_idr(&mut self) {
        self.force_idr = true;
    }

    fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
        if self.session.is_null() {
            return Err("VideoToolboxEncoder not configured".to_owned());
        }
        let pts_us = frame.pts_us();
        let (pb, owned_pb): (CVPixelBufferRef, bool) = match frame {
            MediaFrameInput::CvPixelBuffer {
                width,
                height,
                pixel_buffer,
                ..
            } => {
                if *width == 0 || *height == 0 || pixel_buffer.as_ptr().is_null() {
                    return Err(format!("invalid CvPixelBuffer input {}x{}", width, height));
                }
                (pixel_buffer.as_ptr(), false)
            }
            MediaFrameInput::BgraCpu {
                width,
                height,
                stride,
                data,
                ..
            } => {
                let row_bytes = usize::from(*width) * 4;
                let src_bpr = *stride as usize;
                if *width == 0 || *height == 0 || src_bpr < row_bytes {
                    return Err(format!(
                        "invalid BGRA frame geometry {}x{} stride={src_bpr}",
                        width, height
                    ));
                }
                let needed = src_bpr
                    .checked_mul(usize::from(*height))
                    .ok_or_else(|| "BGRA frame stride overflow".to_owned())?;
                if data.len() < needed {
                    return Err(format!(
                        "BGRA frame data truncated: {} < {needed}",
                        data.len()
                    ));
                }
                let mut pb: CVPixelBufferRef = ptr::null_mut();
                // SAFETY: creating a temporary BGRA CVPixelBuffer for encode input.
                let create_rc = unsafe {
                    CVPixelBufferCreate(
                        kCFAllocatorDefault,
                        usize::from(*width),
                        usize::from(*height),
                        CV_PIXEL_FORMAT_32BGRA,
                        ptr::null(),
                        &mut pb,
                    )
                };
                if create_rc != 0 || pb.is_null() {
                    return Err(format!("CVPixelBufferCreate failed (OSStatus {create_rc})"));
                }

                // Copy rows into locked CVPixelBuffer, aborting cleanly if lock fails.
                // SAFETY: locking newly created CVPixelBuffer, verifying pointer/stride, copying bounded rows.
                let copy_res: Result<(), String> = unsafe {
                    let lock_rc = CVPixelBufferLockBaseAddress(pb, 0);
                    if lock_rc != 0 {
                        Err(format!(
                            "CVPixelBufferLockBaseAddress failed (OSStatus {lock_rc})"
                        ))
                    } else {
                        let dst_base = CVPixelBufferGetBaseAddress(pb).cast::<u8>();
                        let dst_bpr = CVPixelBufferGetBytesPerRow(pb);
                        let res = if dst_base.is_null() || dst_bpr < row_bytes {
                            Err(format!(
                                "CVPixelBuffer base address null or stride {dst_bpr} < {row_bytes}"
                            ))
                        } else {
                            for row in 0..usize::from(*height) {
                                ptr::copy_nonoverlapping(
                                    data.as_ptr().add(row * src_bpr),
                                    dst_base.add(row * dst_bpr),
                                    row_bytes,
                                );
                            }
                            Ok(())
                        };
                        let _ = CVPixelBufferUnlockBaseAddress(pb, 0);
                        res
                    }
                };
                if let Err(err) = copy_res {
                    // SAFETY: releasing temporary CVPixelBuffer on error.
                    unsafe { CVPixelBufferRelease(pb) };
                    return Err(err);
                }
                (pb, true)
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
                let w = usize::from(*width);
                let h = usize::from(*height);
                let uv_h = h.div_ceil(2);
                let sy = *y_stride as usize;
                let suv = *uv_stride as usize;
                let uv_row_bytes = w.div_ceil(2) * 2;
                if w < 2 || h < 2 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
                    return Err(format!("invalid NV12 frame geometry {w}x{h}"));
                }
                let y_need = sy
                    .checked_mul(h)
                    .ok_or_else(|| "NV12 Y stride overflow".to_owned())?;
                let uv_need = suv
                    .checked_mul(uv_h)
                    .ok_or_else(|| "NV12 UV stride overflow".to_owned())?;
                if sy < w
                    || suv < uv_row_bytes
                    || y_plane.len() < y_need
                    || uv_plane.len() < uv_need
                {
                    return Err("NV12 plane stride or length invalid".to_owned());
                }
                let pix_fmt = if color_info.is_full_range() {
                    CV_PIXEL_FORMAT_420F
                } else {
                    CV_PIXEL_FORMAT_420V
                };
                let mut pb: CVPixelBufferRef = ptr::null_mut();
                // SAFETY: creating a temporary 2-plane NV12 CVPixelBuffer for encode input.
                let create_rc = unsafe {
                    CVPixelBufferCreate(kCFAllocatorDefault, w, h, pix_fmt, ptr::null(), &mut pb)
                };
                if create_rc != 0 || pb.is_null() {
                    return Err(format!(
                        "CVPixelBufferCreate(NV12) failed (OSStatus {create_rc})"
                    ));
                }
                // SAFETY: locking newly created planar CVPixelBuffer and copying bounded Y/UV rows.
                let copy_res: Result<(), String> = unsafe {
                    let lock_rc = CVPixelBufferLockBaseAddress(pb, 0);
                    if lock_rc != 0 {
                        Err(format!(
                            "CVPixelBufferLockBaseAddress(NV12) failed (OSStatus {lock_rc})"
                        ))
                    } else {
                        let y_dst = CVPixelBufferGetBaseAddressOfPlane(pb, 0).cast::<u8>();
                        let y_dst_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                        let uv_dst = CVPixelBufferGetBaseAddressOfPlane(pb, 1).cast::<u8>();
                        let uv_dst_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
                        let res = if y_dst.is_null()
                            || uv_dst.is_null()
                            || y_dst_bpr < w
                            || uv_dst_bpr < uv_row_bytes
                        {
                            Err("NV12 CVPixelBuffer plane pointers or strides invalid".to_owned())
                        } else {
                            for row in 0..h {
                                ptr::copy_nonoverlapping(
                                    y_plane.as_ptr().add(row * sy),
                                    y_dst.add(row * y_dst_bpr),
                                    w,
                                );
                            }
                            for row in 0..uv_h {
                                ptr::copy_nonoverlapping(
                                    uv_plane.as_ptr().add(row * suv),
                                    uv_dst.add(row * uv_dst_bpr),
                                    uv_row_bytes,
                                );
                            }
                            Ok(())
                        };
                        let _ = CVPixelBufferUnlockBaseAddress(pb, 0);
                        res
                    }
                };
                if let Err(err) = copy_res {
                    // SAFETY: releasing temporary NV12 CVPixelBuffer on error.
                    unsafe { CVPixelBufferRelease(pb) };
                    return Err(err);
                }
                (pb, true)
            }
        };

        let requested_idr = self.force_idr;
        let mut frame_props: CFMutableDictionaryRef = ptr::null_mut();
        if requested_idr {
            // SAFETY: constructing 1-entry dictionary requesting a forced keyframe.
            unsafe {
                frame_props = CFDictionaryCreateMutable(
                    kCFAllocatorDefault,
                    1,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                );
                if !frame_props.is_null() {
                    CFDictionarySetValue(
                        frame_props,
                        kVTEncodeFrameOptionKey_ForceKeyFrame,
                        kCFBooleanTrue,
                    );
                }
            }
        }

        let mut info_flags: u32 = 0;
        // SAFETY: encoding `pb` and completing synchronously for low-latency 0-B-frame output.
        let enc_rc = unsafe {
            let rc = VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                CMTime::from_micros(pts_us),
                CMTime::INVALID,
                frame_props.cast(),
                ptr::null_mut(),
                &mut info_flags,
            );
            if !frame_props.is_null() {
                CFRelease(frame_props.cast());
            }
            if owned_pb {
                CVPixelBufferRelease(pb);
            }
            if rc == 0 {
                let _ = VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID);
            }
            rc
        };
        if enc_rc != 0 {
            return Err(format!(
                "VTCompressionSessionEncodeFrame failed (OSStatus {enc_rc})"
            ));
        }
        if requested_idr {
            self.force_idr = false;
        }

        let Some(state) = self.cb_state.as_ref() else {
            return Ok(Vec::new());
        };
        let mut units = state.units.lock().unwrap_or_else(|e| e.into_inner());
        for u in units.iter_mut() {
            u.pts_us = pts_us;
        }
        Ok(std::mem::take(&mut *units))
    }
}

struct DecoderCallbackState {
    decoded: Mutex<Option<DecodedSurface>>,
    last_error: Mutex<Option<OSStatus>>,
}

/// Refcounted macOS `CVPixelBufferRef` wrapper (`CVPixelBufferRetain` / `CVPixelBufferRelease`).
///
/// Enables zero-copy `ScreenCaptureKit` `IOSurface`-backed `CVPixelBuffer` submission into
/// [`VideoToolboxEncoder`] as well as GPU-fence-retained decoded surfaces (`SurfaceLease`).
pub struct RetainedPixelBuffer(*mut c_void);

// SAFETY: `CVPixelBufferRef` is thread-safe for `CVPixelBufferRetain`/`CVPixelBufferRelease`.
unsafe impl Send for RetainedPixelBuffer {}

impl RetainedPixelBuffer {
    /// Retain a borrowed non-null `CVPixelBufferRef` (`CVPixelBufferRetain`).
    ///
    /// # Safety
    /// `ptr` must be a valid `CVPixelBufferRef` (or null, which returns `None`).
    pub unsafe fn retain_raw(ptr: *mut c_void) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: caller guarantees `ptr` is a live `CVPixelBufferRef`.
        Some(Self(unsafe { CVPixelBufferRetain(ptr) }))
    }

    /// Take ownership of an already-retained `CVPixelBufferRef` without adding a retain count.
    ///
    /// # Safety
    /// Caller transfers one owned retain count of a valid `CVPixelBufferRef` (or null -> `None`).
    pub unsafe fn from_retained_raw(ptr: *mut c_void) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    /// Raw `CVPixelBufferRef` pointer valid for the lifetime of `self`.
    #[must_use]
    pub const fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Clone for RetainedPixelBuffer {
    fn clone(&self) -> Self {
        if self.0.is_null() {
            Self(ptr::null_mut())
        } else {
            // SAFETY: `self.0` is a live retained `CVPixelBufferRef`.
            Self(unsafe { CVPixelBufferRetain(self.0) })
        }
    }
}

impl std::fmt::Debug for RetainedPixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RetainedPixelBuffer").field(&self.0).finish()
    }
}

impl PartialEq for RetainedPixelBuffer {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for RetainedPixelBuffer {}

impl Drop for RetainedPixelBuffer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: matches `CVPixelBufferRetain` acquired on construction/clone.
            unsafe { CVPixelBufferRelease(self.0) };
        }
    }
}

extern "C" fn vt_decode_output_cb(
    ref_con: *mut c_void,
    _source_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: CVImageBufferRef,
    pts: CMTime,
    _duration: CMTime,
) {
    if ref_con.is_null() {
        return;
    }
    // SAFETY: `ref_con` points to the live `DecoderCallbackState` owned by `VideoToolboxDecoder`.
    let state = unsafe { &*(ref_con as *const DecoderCallbackState) };
    if status != 0 {
        *state.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
        return;
    }
    if image_buffer.is_null() {
        return;
    }
    // SAFETY: querying IOSurface ID and backing IOSurface dimensions of decoded `CVPixelBuffer`.
    let (iosurface_id, width, height) = unsafe {
        let surf = CVPixelBufferGetIOSurface(image_buffer);
        if surf.is_null() {
            return;
        }
        (
            IOSurfaceGetID(surf),
            IOSurfaceGetWidth(surf) as u32,
            IOSurfaceGetHeight(surf) as u32,
        )
    };
    if iosurface_id == 0 || width == 0 || height == 0 {
        return;
    }
    // Latest-wins eviction: drop any unpresented older frame BEFORE storing the newest frame.
    let evicted = state
        .decoded
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    drop(evicted);

    // Retain the CVPixelBuffer until Stage's GPU fence (`on_submitted_work_done`) drops `lease`!
    // SAFETY: retaining `image_buffer` balances `CVPixelBufferRelease` inside `RetainedPixelBuffer::drop`.
    let retained = RetainedPixelBuffer(unsafe { CVPixelBufferRetain(image_buffer) });
    let lease = SurfaceLease::new(move || {
        drop(retained);
    });
    let pts_us = if pts.timescale > 0 && pts.value >= 0 {
        ((pts.value as u128) * 1_000_000 / (pts.timescale as u128)) as u64
    } else {
        0
    };
    let surface = DecodedSurface::GpuHandle {
        handle: GpuSurfaceHandle::IoSurface {
            iosurface_id,
            width,
            height,
            format: PixelFormat::Bgra8,
            premultiplied: false,
        },
        pts_us,
        lease,
    };
    let mut slot = state.decoded.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(surface);
}

/// Native macOS `VTDecompressionSession` decoder outputting zero-copy `kCVPixelFormatType_32BGRA`
/// `IOSurface`s guarded by a 3-slot [`SurfaceSlotPool`] + [`SurfaceLease`].
pub struct VideoToolboxDecoder {
    codec: CodecId,
    policy: VideoToolboxPolicy,
    format_desc: CMVideoFormatDescriptionRef,
    session: VTDecompressionSessionRef,
    active_param_sets: Vec<Vec<u8>>,
    cb_state: Option<Box<DecoderCallbackState>>,
    session_broken: bool,
    awaiting_idr: bool,
}

// SAFETY: `VTDecompressionSessionRef` and `CMVideoFormatDescriptionRef` are owned exclusively by
// `VideoToolboxDecoder` and mutated only through `&mut self`.
unsafe impl Send for VideoToolboxDecoder {}

impl VideoToolboxDecoder {
    /// Construct a new `VideoToolboxDecoder` with a 3-slot `IOSurface` retention pool.
    pub fn new(codec: CodecId, policy: VideoToolboxPolicy) -> Result<Self, String> {
        let _ = codec_fourcc(codec)?;
        if policy.pixel_format != CV_PIXEL_FORMAT_32BGRA {
            return Err(format!(
                "VideoToolboxDecoder currently supports CV_PIXEL_FORMAT_32BGRA only, not {:#010x}",
                policy.pixel_format
            ));
        }
        Ok(Self {
            codec,
            policy,
            format_desc: ptr::null(),
            session: ptr::null_mut(),
            active_param_sets: Vec::new(),
            cb_state: None,
            session_broken: false,
            awaiting_idr: true,
        })
    }

    fn teardown(&mut self) {
        if !self.session.is_null() {
            // SAFETY: invalidate and release decompression session before dropping `cb_state`.
            unsafe {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast());
            }
            self.session = ptr::null_mut();
        }
        if !self.format_desc.is_null() {
            // SAFETY: releasing owned CMVideoFormatDescription.
            unsafe { CFRelease(self.format_desc) };
            self.format_desc = ptr::null();
        }
        self.active_param_sets.clear();
        self.cb_state = None;
        self.session_broken = false;
    }

    fn ensure_session_from_params(&mut self, param_sets: &[&[u8]]) -> Result<(), String> {
        if param_sets.is_empty() {
            return Err("cannot initialize VideoToolbox decoder without parameter sets".to_owned());
        }
        self.teardown();
        let ptrs: Vec<*const u8> = param_sets.iter().map(|s| s.as_ptr()).collect();
        let sizes: Vec<usize> = param_sets.iter().map(|s| s.len()).collect();
        let mut fmt: CMVideoFormatDescriptionRef = ptr::null();
        // SAFETY: creating CMVideoFormatDescription from valid slice pointers & lengths.
        let rc = unsafe {
            match self.codec {
                CodecId::H264AnnexB => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    kCFAllocatorDefault,
                    param_sets.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut fmt,
                ),
                CodecId::HevcAnnexB => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    kCFAllocatorDefault,
                    param_sets.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    ptr::null(),
                    &mut fmt,
                ),
                _ => -1,
            }
        };
        if rc != 0 || fmt.is_null() {
            return Err(format!(
                "CMVideoFormatDescriptionCreate failed (OSStatus {rc})"
            ));
        }

        // Destination pixel buffer attributes: kCVPixelFormatType_32BGRA + IOSurface + Metal!
        // SAFETY: constructing CoreFoundation dictionaries for Metal-compatible IOSurface BGRA output.
        let dst_attrs = unsafe {
            let dict = CFDictionaryCreateMutable(
                kCFAllocatorDefault,
                3,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let iosurf_dict = CFDictionaryCreateMutable(
                kCFAllocatorDefault,
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let pf_i32 = self.policy.pixel_format as i32;
            let pf_num = CFNumberCreate(
                kCFAllocatorDefault,
                K_CF_NUMBER_SINT32_TYPE,
                (&pf_i32 as *const i32).cast(),
            );
            if !dict.is_null() && !pf_num.is_null() {
                CFDictionarySetValue(dict, kCVPixelBufferPixelFormatTypeKey, pf_num);
            }
            if !dict.is_null() && !iosurf_dict.is_null() {
                CFDictionarySetValue(
                    dict,
                    kCVPixelBufferIOSurfacePropertiesKey,
                    iosurf_dict.cast(),
                );
            }
            if !dict.is_null() {
                CFDictionarySetValue(dict, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
            }
            if !pf_num.is_null() {
                CFRelease(pf_num);
            }
            if !iosurf_dict.is_null() {
                CFRelease(iosurf_dict.cast());
            }
            dict
        };

        let state = Box::new(DecoderCallbackState {
            decoded: Mutex::new(None),
            last_error: Mutex::new(None),
        });
        let cb_record = VTDecompressionOutputCallbackRecord {
            decompression_output_callback: vt_decode_output_cb,
            decompression_output_ref_con: (&*state as *const DecoderCallbackState)
                .cast_mut()
                .cast::<c_void>(),
        };

        let mut session: VTDecompressionSessionRef = ptr::null_mut();
        // SAFETY: creating decompression session with owned `fmt`, `dst_attrs`, and `cb_record`.
        let status = unsafe {
            let s = VTDecompressionSessionCreate(
                kCFAllocatorDefault,
                fmt,
                ptr::null(),
                dst_attrs.cast(),
                &cb_record,
                &mut session,
            );
            if !dst_attrs.is_null() {
                CFRelease(dst_attrs.cast());
            }
            s
        };
        if status != 0 || session.is_null() {
            // SAFETY: cleaning up `fmt` on session creation failure.
            unsafe { CFRelease(fmt) };
            return Err(format!(
                "VTDecompressionSessionCreate failed (OSStatus {status})"
            ));
        }
        // SAFETY: configuring `kVTDecompressionPropertyKey_RealTime` on the newly created session.
        unsafe {
            let rt = if self.policy.real_time {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            };
            let _ = VTSessionSetProperty(session, kVTDecompressionPropertyKey_RealTime, rt);
        }
        self.format_desc = fmt;
        self.session = session;
        self.active_param_sets = param_sets.iter().map(|p| p.to_vec()).collect();
        self.cb_state = Some(state);
        self.session_broken = false;
        Ok(())
    }
}

impl Drop for VideoToolboxDecoder {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl MediaDecoder for VideoToolboxDecoder {
    fn codec_id(&self) -> CodecId {
        self.codec
    }

    fn configure(&mut self, cfg: MediaDecoderConfig) -> Result<(), String> {
        let _ = codec_fourcc(cfg.codec_id)?;
        self.codec = cfg.codec_id;
        self.teardown();
        self.awaiting_idr = true;
        Ok(())
    }

    fn decode(&mut self, unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String> {
        if unit.codec_id != self.codec {
            return Err(format!(
                "VideoToolboxDecoder expected {:?}, got {:?}",
                self.codec, unit.codec_id
            ));
        }
        let params = extract_parameter_sets(self.codec, &unit.payload);
        // Recreate `VTDecompressionSession` on first init, when parameter sets change, or when
        // a previous decode error (`kVTInvalidSessionErr`, etc.) marked the session broken.
        let params_changed = !params.is_empty()
            && (self.active_param_sets.len() != params.len()
                || self
                    .active_param_sets
                    .iter()
                    .zip(params.iter())
                    .any(|(cur, next)| cur.as_slice() != *next));
        if self.session.is_null() || self.session_broken || params_changed {
            if !params.is_empty() {
                self.ensure_session_from_params(&params)?;
            } else if self.session_broken
                && unit.flags.is_idr()
                && !self.active_param_sets.is_empty()
            {
                let saved = self.active_param_sets.clone();
                let refs: Vec<&[u8]> = saved.iter().map(Vec::as_slice).collect();
                self.ensure_session_from_params(&refs)?;
            }
        }
        if unit.flags.is_config_only() {
            return Ok(None);
        }
        if self.session.is_null() || self.session_broken || self.format_desc.is_null() {
            return Err("VideoToolboxDecoder waiting for IDR with parameter sets".to_owned());
        }
        let mut avcc = annex_b_to_avcc(&unit.payload, self.codec, true);
        if avcc.is_empty() {
            return Ok(None);
        }
        let is_idr = unit.flags.is_idr() || avcc_contains_idr(self.codec, &avcc);
        if self.awaiting_idr && !is_idr {
            return Err(
                "VideoToolboxDecoder waiting for IDR keyframe after flush or decode error"
                    .to_owned(),
            );
        }
        if let Some(state) = self.cb_state.as_ref() {
            *state.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }

        let mut block: CMBlockBufferRef = ptr::null_mut();
        let mut sample: CMSampleBufferRef = ptr::null_mut();
        let sample_size = avcc.len();
        let timing = CMSampleTimingInfo {
            duration: CMTime::INVALID,
            presentation_time_stamp: CMTime::from_micros(unit.pts_us),
            decode_time_stamp: CMTime::INVALID,
        };
        // SAFETY: `avcc` and `timing` remain alive through synchronous
        // `VTDecompressionSessionDecodeFrame` + `VTDecompressionSessionWaitForAsynchronousFrames`;
        // `kCFAllocatorNull` prevents `CFRelease(block)` from freeing Rust-owned `avcc` memory
        // (passing NULL would default to `kCFAllocatorDefault` and double-free!).
        let rc = unsafe {
            let b_rc = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                avcc.as_mut_ptr().cast(),
                avcc.len(),
                kCFAllocatorNull,
                ptr::null(),
                0,
                avcc.len(),
                0,
                &mut block,
            );
            if b_rc != 0 || block.is_null() {
                return Err(format!(
                    "CMBlockBufferCreateWithMemoryBlock failed (OSStatus {b_rc})"
                ));
            }
            let s_rc = CMSampleBufferCreateReady(
                kCFAllocatorDefault,
                block,
                self.format_desc,
                1,
                1,
                (&timing as *const CMSampleTimingInfo).cast(),
                1,
                &sample_size,
                &mut sample,
            );
            if s_rc != 0 || sample.is_null() {
                CFRelease(block.cast());
                return Err(format!(
                    "CMSampleBufferCreateReady failed (OSStatus {s_rc})"
                ));
            }
            let mut info_flags: u32 = 0;
            let d_rc = VTDecompressionSessionDecodeFrame(
                self.session,
                sample,
                0,
                ptr::null_mut(),
                &mut info_flags,
            );
            let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            CFRelease(sample.cast());
            CFRelease(block.cast());
            d_rc
        };
        let cb_err = self.cb_state.as_ref().and_then(|s| {
            s.last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        });
        if rc != 0 || cb_err.is_some() {
            self.session_broken = true;
            self.awaiting_idr = true;
            if let Some(state) = self.cb_state.as_ref() {
                let _ = state
                    .decoded
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
            }
            let status = if rc != 0 { rc } else { cb_err.unwrap_or(-1) };
            return Err(format!(
                "VTDecompressionSession decode failed (OSStatus {status})"
            ));
        }
        if is_idr {
            self.awaiting_idr = false;
        }
        let Some(state) = self.cb_state.as_ref() else {
            return Ok(None);
        };
        Ok(state
            .decoded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take())
    }

    fn flush_gop(&mut self) {
        self.awaiting_idr = true;
        if !self.session.is_null() {
            // SAFETY: draining any asynchronous decode callbacks on GOP flush.
            unsafe {
                let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            }
        }
        if let Some(state) = self.cb_state.as_ref() {
            let _ = state
                .decoded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            *state.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}
