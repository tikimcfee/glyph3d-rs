//! Ultra-low-latency 2.5 ms (`120`-sample) stereo 48 kHz Opus audio codec, lock-free SPSC
//! playout ring with jitter-sized adaptive buffering & treble-safe clock-drift micro-resampling,
//! and tiny zero-dep base64 helper (used by `PairedControlMsg::CursorShape`).
//!
//! Codec backends (zero external crates, Hardened Runtime compliant):
//! - **Linux:** `dlopen("libopus.so.0")` (`OPUS_APPLICATION_RESTRICTED_LOWDELAY`, CELT-only,
//!   2.5 ms lookahead, native Opus PLC on lost packets).
//! - **macOS:** built-in Apple `AudioToolbox.framework` (`AudioConverter` with `kAudioFormatOpus`
//!   at 48 kHz stereo 120-sample frames + native PLC — zero Homebrew dylibs, passes macOS Hardened
//!   Runtime Library Validation inside signed `.app` bundles).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Canonical fleet KVM audio sample rate (`48 kHz`).
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// Canonical fleet KVM audio channel count (`2` = interleaved stereo `L, R`).
pub const AUDIO_CHANNELS: u8 = 2;
/// Canonical fleet KVM Opus packet duration in microseconds (`2500 us` = `2.5 ms`).
pub const AUDIO_FRAME_US: u64 = 2_500;
/// Rounded legacy millisecond tag for `AudioConfig::frame_ms` (exact count in `frame_samples`).
pub const AUDIO_FRAME_MS: u8 = 3;
/// Samples per channel in one 2.5 ms frame (`48_000 * 2.5 / 1000 = 120`).
pub const AUDIO_FRAME_SAMPLES: usize = 120;
/// Interleaved `f32` samples per 2.5 ms stereo frame (`120 * 2 = 240`).
pub const AUDIO_FRAME_FLOATS: usize = AUDIO_FRAME_SAMPLES * (AUDIO_CHANNELS as usize);
/// Default low-latency stereo 2.5 ms Opus bitrate (`160 kbps` ≈ `50 B` per packet).
pub const AUDIO_DEFAULT_BITRATE_BPS: i32 = 160_000;
/// Maximum encoded Opus packet size accepted on the wire (`<= MAX_DESK_RT_DATAGRAM_BYTES - 17`).
pub const AUDIO_MAX_PACKET_BYTES: usize = 1024;

// ============================================================================
// Tiny zero-dep Base64 (RFC 4648 standard alphabet) for `CursorShape.rgba_b64`
// ============================================================================

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode raw bytes to standard Base64 (RFC 4648).
#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = u32::from(input[i]);
        let b1 = if i + 1 < input.len() {
            u32::from(input[i + 1])
        } else {
            0
        };
        let b2 = if i + 2 < input.len() {
            u32::from(input[i + 2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ENC[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_ENC[((n >> 12) & 0x3f) as usize] as char);
        if i + 1 < input.len() {
            out.push(B64_ENC[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(B64_ENC[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

/// Decode standard Base64 (RFC 4648), enforcing `max_out_bytes` to prevent hostile expansion.
///
/// # Errors
/// Returns an error on malformed Base64 or if the decoded payload exceeds `max_out_bytes`.
pub fn base64_decode_bounded(input: &str, max_out_bytes: usize) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err("base64 length must be a multiple of 4".to_owned());
    }
    let est = (bytes.len() / 4) * 3;
    if est > max_out_bytes.saturating_add(3) {
        return Err(format!("base64 payload exceeds {max_out_bytes} byte cap"));
    }
    let dec = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 byte 0x{b:02x}")),
        }
    };
    let mut out = Vec::with_capacity(est.min(max_out_bytes));
    for chunk in bytes.as_chunks::<4>().0 {
        let v0 = u32::from(dec(chunk[0])?);
        let v1 = u32::from(dec(chunk[1])?);
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        let v2 = if pad2 { 0 } else { u32::from(dec(chunk[2])?) };
        let v3 = if pad3 { 0 } else { u32::from(dec(chunk[3])?) };
        let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((n >> 16) & 0xff) as u8);
        if !pad2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if !pad3 {
            out.push((n & 0xff) as u8);
        }
        if out.len() > max_out_bytes {
            return Err(format!("base64 payload exceeds {max_out_bytes} byte cap"));
        }
    }
    Ok(out)
}

// ============================================================================
// Platform Opus 2.5 ms Low-Delay Codec Backend
// ============================================================================

#[cfg(target_os = "linux")]
mod platform_opus {
    use std::ffi::{c_int, c_void, CStr};
    use std::sync::OnceLock;

    use super::{AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE};

    const OPUS_OK: c_int = 0;
    const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
    const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
    const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;
    const OPUS_SET_DTX_REQUEST: c_int = 4016;
    const OPUS_SET_SIGNAL_REQUEST: c_int = 4024;
    const OPUS_SIGNAL_MUSIC: c_int = 3002;

    type FnEncoderCreate = unsafe extern "C" fn(c_int, c_int, c_int, *mut c_int) -> *mut c_void;
    type FnEncoderCtl = unsafe extern "C" fn(*mut c_void, c_int, ...) -> c_int;
    type FnEncodeFloat =
        unsafe extern "C" fn(*mut c_void, *const f32, c_int, *mut u8, c_int) -> c_int;
    type FnEncoderDestroy = unsafe extern "C" fn(*mut c_void);
    type FnDecoderCreate = unsafe extern "C" fn(c_int, c_int, *mut c_int) -> *mut c_void;
    type FnDecodeFloat =
        unsafe extern "C" fn(*mut c_void, *const u8, c_int, *mut f32, c_int, c_int) -> c_int;
    type FnDecoderDestroy = unsafe extern "C" fn(*mut c_void);

    struct OpusLib {
        _handle: *mut c_void,
        encoder_create: FnEncoderCreate,
        encoder_ctl: FnEncoderCtl,
        encode_float: FnEncodeFloat,
        encoder_destroy: FnEncoderDestroy,
        decoder_create: FnDecoderCreate,
        decode_float: FnDecodeFloat,
        decoder_destroy: FnDecoderDestroy,
    }

    // SAFETY: `OpusLib` stores read-only process-lifetime function pointers resolved via `dlopen`.
    unsafe impl Send for OpusLib {}
    // SAFETY: `OpusLib` stores read-only process-lifetime function pointers resolved via `dlopen`.
    unsafe impl Sync for OpusLib {}

    fn load_opus_lib() -> Result<&'static OpusLib, String> {
        static LIB: OnceLock<Result<OpusLib, String>> = OnceLock::new();
        LIB.get_or_init(|| {
            let candidates = [c"libopus.so.0", c"libopus.so"];
            let mut handle = std::ptr::null_mut();
            for cand in candidates {
                // SAFETY: `cand` is a valid static NUL-terminated C string.
                let h = unsafe { libc::dlopen(cand.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
                if !h.is_null() {
                    handle = h;
                    break;
                }
            }
            if handle.is_null() {
                return Err("failed to dlopen libopus.so.0 (install opus)".to_owned());
            }
            let sym = |name: &'static CStr| -> Result<*mut c_void, String> {
                // SAFETY: `handle` is a valid dlopen handle and `name` is static NUL-terminated.
                let p = unsafe { libc::dlsym(handle, name.as_ptr()) };
                if p.is_null() {
                    return Err(format!("libopus missing symbol {:?}", name));
                }
                Ok(p)
            };
            // SAFETY: symbol signatures match `opus/opus.h` C ABI on Linux x86_64/aarch64.
            unsafe {
                Ok(OpusLib {
                    _handle: handle,
                    encoder_create: std::mem::transmute::<*mut c_void, FnEncoderCreate>(sym(
                        c"opus_encoder_create",
                    )?),
                    encoder_ctl: std::mem::transmute::<*mut c_void, FnEncoderCtl>(sym(
                        c"opus_encoder_ctl",
                    )?),
                    encode_float: std::mem::transmute::<*mut c_void, FnEncodeFloat>(sym(
                        c"opus_encode_float",
                    )?),
                    encoder_destroy: std::mem::transmute::<*mut c_void, FnEncoderDestroy>(sym(
                        c"opus_encoder_destroy",
                    )?),
                    decoder_create: std::mem::transmute::<*mut c_void, FnDecoderCreate>(sym(
                        c"opus_decoder_create",
                    )?),
                    decode_float: std::mem::transmute::<*mut c_void, FnDecodeFloat>(sym(
                        c"opus_decode_float",
                    )?),
                    decoder_destroy: std::mem::transmute::<*mut c_void, FnDecoderDestroy>(sym(
                        c"opus_decoder_destroy",
                    )?),
                })
            }
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    pub struct NativeOpusEncoder {
        lib: &'static OpusLib,
        raw: *mut c_void,
    }

    // SAFETY: each `OpusEncoder` instance is exclusively owned by `&mut self` (no shared mutation).
    unsafe impl Send for NativeOpusEncoder {}

    impl NativeOpusEncoder {
        pub fn new(bitrate_bps: i32) -> Result<Self, String> {
            let lib = load_opus_lib()?;
            let mut err: c_int = 0;
            // SAFETY: valid sample rate (48 kHz), channels (2), application (2051), and out ptr.
            let raw = unsafe {
                (lib.encoder_create)(
                    AUDIO_SAMPLE_RATE as c_int,
                    c_int::from(AUDIO_CHANNELS),
                    OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                    &mut err,
                )
            };
            if raw.is_null() || err != OPUS_OK {
                return Err(format!("opus_encoder_create failed (err={err})"));
            }
            // SAFETY: `raw` is a newly created valid OpusEncoder; all CTL args are `c_int`.
            unsafe {
                let _ = (lib.encoder_ctl)(raw, OPUS_SET_BITRATE_REQUEST, bitrate_bps as c_int);
                let _ = (lib.encoder_ctl)(raw, OPUS_SET_COMPLEXITY_REQUEST, 5 as c_int);
                let _ = (lib.encoder_ctl)(raw, OPUS_SET_DTX_REQUEST, 0 as c_int);
                let _ = (lib.encoder_ctl)(raw, OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_MUSIC);
            }
            Ok(Self { lib, raw })
        }

        pub fn encode_frame(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize, String> {
            // SAFETY: `self.raw` is valid; caller checked `pcm.len() == AUDIO_FRAME_FLOATS` and
            // `out` has valid writable length.
            let n = unsafe {
                (self.lib.encode_float)(
                    self.raw,
                    pcm.as_ptr(),
                    AUDIO_FRAME_SAMPLES as c_int,
                    out.as_mut_ptr(),
                    out.len().min(c_int::MAX as usize) as c_int,
                )
            };
            if n < 0 {
                return Err(format!("opus_encode_float failed (code={n})"));
            }
            Ok(n as usize)
        }
    }

    impl Drop for NativeOpusEncoder {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: `self.raw` was created by `opus_encoder_create` and is destroyed once.
                unsafe { (self.lib.encoder_destroy)(self.raw) };
                self.raw = std::ptr::null_mut();
            }
        }
    }

    pub struct NativeOpusDecoder {
        lib: &'static OpusLib,
        raw: *mut c_void,
    }

    // SAFETY: each `OpusDecoder` instance is exclusively owned by `&mut self`.
    unsafe impl Send for NativeOpusDecoder {}

    impl NativeOpusDecoder {
        pub fn new() -> Result<Self, String> {
            let lib = load_opus_lib()?;
            let mut err: c_int = 0;
            // SAFETY: valid 48 kHz stereo decoder creation.
            let raw = unsafe {
                (lib.decoder_create)(
                    AUDIO_SAMPLE_RATE as c_int,
                    c_int::from(AUDIO_CHANNELS),
                    &mut err,
                )
            };
            if raw.is_null() || err != OPUS_OK {
                return Err(format!("opus_decoder_create failed (err={err})"));
            }
            Ok(Self { lib, raw })
        }

        pub fn decode_frame(
            &mut self,
            packet: &[u8],
            pcm_out: &mut [f32],
        ) -> Result<usize, String> {
            // SAFETY: `self.raw` is valid; `pcm_out` holds at least `AUDIO_FRAME_FLOATS` floats.
            let n = unsafe {
                (self.lib.decode_float)(
                    self.raw,
                    packet.as_ptr(),
                    packet.len().min(c_int::MAX as usize) as c_int,
                    pcm_out.as_mut_ptr(),
                    AUDIO_FRAME_SAMPLES as c_int,
                    0,
                )
            };
            if n < 0 {
                return Err(format!("opus_decode_float failed (code={n})"));
            }
            Ok(n as usize)
        }

        pub fn decode_plc(&mut self, pcm_out: &mut [f32]) -> Result<usize, String> {
            // SAFETY: passing NULL data with len=0 invokes native Opus Packet Loss Concealment.
            let n = unsafe {
                (self.lib.decode_float)(
                    self.raw,
                    std::ptr::null(),
                    0,
                    pcm_out.as_mut_ptr(),
                    AUDIO_FRAME_SAMPLES as c_int,
                    0,
                )
            };
            if n < 0 {
                return Err(format!("opus_decode_float PLC failed (code={n})"));
            }
            Ok(n as usize)
        }
    }

    impl Drop for NativeOpusDecoder {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: `self.raw` was created by `opus_decoder_create` and is destroyed once.
                unsafe { (self.lib.decoder_destroy)(self.raw) };
                self.raw = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform_opus {
    use std::ffi::c_void;

    use super::{AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE};

    const FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
    const FORMAT_OPUS: u32 = u32::from_be_bytes(*b"opus");
    const FLAG_IS_FLOAT: u32 = 1 << 0;
    const FLAG_IS_PACKED: u32 = 1 << 3;
    const PROP_PRIME_METHOD: u32 = u32::from_be_bytes(*b"prmm");
    const PROP_ENCODE_BITRATE: u32 = u32::from_be_bytes(*b"brat");
    const PRIME_METHOD_NONE: u32 = 2;
    /// Custom non-zero status telling `AudioConverterFillComplexBuffer` "need more input (not EOF)".
    const STATUS_MORE_INPUT: i32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamBasicDescription {
        sample_rate: f64,
        format_id: u32,
        format_flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
        bytes_per_frame: u32,
        channels_per_frame: u32,
        bits_per_channel: u32,
        reserved: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct AudioStreamPacketDescription {
        start_offset: i64,
        variable_frames_in_packet: u32,
        data_byte_size: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioBuffer {
        number_channels: u32,
        data_byte_size: u32,
        data: *mut c_void,
    }

    #[repr(C)]
    struct AudioBufferList {
        number_buffers: u32,
        buffers: [AudioBuffer; 1],
    }

    type ComplexInputDataProc = unsafe extern "C" fn(
        converter: *mut c_void,
        io_number_data_packets: *mut u32,
        io_data: *mut AudioBufferList,
        out_data_packet_description: *mut *mut AudioStreamPacketDescription,
        in_user_data: *mut c_void,
    ) -> i32;

    #[link(name = "AudioToolbox", kind = "framework")]
    extern "C" {
        fn AudioConverterNew(
            in_source_format: *const AudioStreamBasicDescription,
            in_destination_format: *const AudioStreamBasicDescription,
            out_audio_converter: *mut *mut c_void,
        ) -> i32;
        fn AudioConverterSetProperty(
            in_audio_converter: *mut c_void,
            in_property_id: u32,
            in_property_data_size: u32,
            in_property_data: *const c_void,
        ) -> i32;
        fn AudioConverterFillComplexBuffer(
            in_audio_converter: *mut c_void,
            in_input_data_proc: ComplexInputDataProc,
            in_input_data_proc_user_data: *mut c_void,
            io_output_data_packet_size: *mut u32,
            out_output_data: *mut AudioBufferList,
            out_packet_description: *mut AudioStreamPacketDescription,
        ) -> i32;
        fn AudioConverterDispose(in_audio_converter: *mut c_void) -> i32;
    }

    fn pcm_asbd() -> AudioStreamBasicDescription {
        let ch = u32::from(AUDIO_CHANNELS);
        AudioStreamBasicDescription {
            sample_rate: f64::from(AUDIO_SAMPLE_RATE),
            format_id: FORMAT_LINEAR_PCM,
            format_flags: FLAG_IS_FLOAT | FLAG_IS_PACKED,
            bytes_per_packet: 4 * ch,
            frames_per_packet: 1,
            bytes_per_frame: 4 * ch,
            channels_per_frame: ch,
            bits_per_channel: 32,
            reserved: 0,
        }
    }

    fn opus_asbd() -> AudioStreamBasicDescription {
        AudioStreamBasicDescription {
            sample_rate: f64::from(AUDIO_SAMPLE_RATE),
            format_id: FORMAT_OPUS,
            format_flags: 0,
            bytes_per_packet: 0,
            frames_per_packet: AUDIO_FRAME_SAMPLES as u32,
            bytes_per_frame: 0,
            channels_per_frame: u32::from(AUDIO_CHANNELS),
            bits_per_channel: 0,
            reserved: 0,
        }
    }

    struct DecodeInputCtx {
        data: *const u8,
        len: u32,
        frames: u32,
        used: bool,
        pd: AudioStreamPacketDescription,
    }

    unsafe extern "C" fn decode_input_proc(
        _converter: *mut c_void,
        io_number_data_packets: *mut u32,
        io_data: *mut AudioBufferList,
        out_desc: *mut *mut AudioStreamPacketDescription,
        user_data: *mut c_void,
    ) -> i32 {
        // SAFETY: `user_data` points to our stack-pinned `DecodeInputCtx` for the duration of
        // `AudioConverterFillComplexBuffer`, and AudioToolbox passes valid out pointers.
        let ctx = unsafe { &mut *user_data.cast::<DecodeInputCtx>() };
        if ctx.used {
            // SAFETY: AudioToolbox passes a valid non-null `io_number_data_packets` pointer.
            unsafe { *io_number_data_packets = 0 };
            return STATUS_MORE_INPUT;
        }
        ctx.used = true;
        // SAFETY: AudioToolbox passes valid non-null `io_data` (with at least 1 buffer) and
        // `io_number_data_packets`; `ctx.pd` outlives this callback invocation.
        unsafe {
            (*io_data).number_buffers = 1;
            (*io_data).buffers[0].number_channels = u32::from(AUDIO_CHANNELS);
            (*io_data).buffers[0].data_byte_size = ctx.len;
            (*io_data).buffers[0].data = ctx.data.cast_mut().cast();
            if !out_desc.is_null() {
                ctx.pd = AudioStreamPacketDescription {
                    start_offset: 0,
                    variable_frames_in_packet: ctx.frames,
                    data_byte_size: ctx.len,
                };
                *out_desc = &mut ctx.pd;
            }
            *io_number_data_packets = 1;
        }
        0
    }

    struct EncodeInputCtx {
        data: *const f32,
        bytes: u32,
        frames: u32,
        used: bool,
    }

    unsafe extern "C" fn encode_input_proc(
        _converter: *mut c_void,
        io_number_data_packets: *mut u32,
        io_data: *mut AudioBufferList,
        _out_desc: *mut *mut AudioStreamPacketDescription,
        user_data: *mut c_void,
    ) -> i32 {
        // SAFETY: `user_data` points to our stack-pinned `EncodeInputCtx`.
        let ctx = unsafe { &mut *user_data.cast::<EncodeInputCtx>() };
        if ctx.used {
            // SAFETY: AudioToolbox passes a valid non-null `io_number_data_packets` pointer.
            unsafe { *io_number_data_packets = 0 };
            return STATUS_MORE_INPUT;
        }
        ctx.used = true;
        // SAFETY: AudioToolbox passes valid non-null `io_data` (with at least 1 buffer) and
        // `io_number_data_packets`.
        unsafe {
            (*io_data).number_buffers = 1;
            (*io_data).buffers[0].number_channels = u32::from(AUDIO_CHANNELS);
            (*io_data).buffers[0].data_byte_size = ctx.bytes;
            (*io_data).buffers[0].data = ctx.data.cast_mut().cast();
            *io_number_data_packets = ctx.frames;
        }
        0
    }

    pub struct NativeOpusEncoder {
        conv: *mut c_void,
    }

    // SAFETY: `AudioConverterRef` is owned exclusively by `&mut self`.
    unsafe impl Send for NativeOpusEncoder {}

    impl NativeOpusEncoder {
        pub fn new(bitrate_bps: i32) -> Result<Self, String> {
            let src = pcm_asbd();
            let dst = opus_asbd();
            let mut conv = std::ptr::null_mut();
            // SAFETY: valid ASBD pointers and output pointer.
            let st = unsafe { AudioConverterNew(&src, &dst, &mut conv) };
            if st != 0 || conv.is_null() {
                return Err(format!(
                    "AudioToolbox Opus encoder init failed (status={st})"
                ));
            }
            let rate = bitrate_bps.max(16_000) as u32;
            // SAFETY: setting optional bitrate property on valid `AudioConverterRef`.
            unsafe {
                let _ = AudioConverterSetProperty(
                    conv,
                    PROP_ENCODE_BITRATE,
                    std::mem::size_of::<u32>() as u32,
                    (&raw const rate).cast(),
                );
            }
            Ok(Self { conv })
        }

        pub fn encode_frame(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize, String> {
            let mut ctx = EncodeInputCtx {
                data: pcm.as_ptr(),
                bytes: std::mem::size_of_val(pcm) as u32,
                frames: AUDIO_FRAME_SAMPLES as u32,
                used: false,
            };
            let mut abl = AudioBufferList {
                number_buffers: 1,
                buffers: [AudioBuffer {
                    number_channels: u32::from(AUDIO_CHANNELS),
                    data_byte_size: out.len() as u32,
                    data: out.as_mut_ptr().cast(),
                }],
            };
            let mut out_packets: u32 = 1;
            let mut out_pd = AudioStreamPacketDescription::default();
            // SAFETY: `self.conv`, `ctx`, `abl`, and `out_pd` are valid for the call duration.
            let st = unsafe {
                AudioConverterFillComplexBuffer(
                    self.conv,
                    encode_input_proc,
                    (&raw mut ctx).cast(),
                    &mut out_packets,
                    &mut abl,
                    &mut out_pd,
                )
            };
            if st != 0 && st != STATUS_MORE_INPUT {
                return Err(format!("AudioToolbox Opus encode failed (status={st})"));
            }
            if out_packets == 0 {
                return Ok(0);
            }
            Ok(out_pd.data_byte_size as usize)
        }
    }

    impl Drop for NativeOpusEncoder {
        fn drop(&mut self) {
            if !self.conv.is_null() {
                // SAFETY: `self.conv` was created by `AudioConverterNew` and is disposed once.
                unsafe { AudioConverterDispose(self.conv) };
                self.conv = std::ptr::null_mut();
            }
        }
    }

    pub struct NativeOpusDecoder {
        conv: *mut c_void,
    }

    // SAFETY: `AudioConverterRef` is owned exclusively by `&mut self`.
    unsafe impl Send for NativeOpusDecoder {}

    impl NativeOpusDecoder {
        pub fn new() -> Result<Self, String> {
            let src = opus_asbd();
            let dst = pcm_asbd();
            let mut conv = std::ptr::null_mut();
            // SAFETY: valid ASBD pointers and output pointer.
            let st = unsafe { AudioConverterNew(&src, &dst, &mut conv) };
            if st != 0 || conv.is_null() {
                return Err(format!(
                    "AudioToolbox Opus decoder init failed (status={st})"
                ));
            }
            let prime = PRIME_METHOD_NONE;
            // SAFETY: setting `kAudioConverterPrimeMethod = kConverterPrimeMethod_None` avoids
            // leading silence frames on streaming packets.
            unsafe {
                let _ = AudioConverterSetProperty(
                    conv,
                    PROP_PRIME_METHOD,
                    std::mem::size_of::<u32>() as u32,
                    (&raw const prime).cast(),
                );
            }
            Ok(Self { conv })
        }

        fn run_decode(
            &mut self,
            data: *const u8,
            len: u32,
            pcm_out: &mut [f32],
        ) -> Result<usize, String> {
            let mut ctx = DecodeInputCtx {
                data,
                len,
                frames: AUDIO_FRAME_SAMPLES as u32,
                used: false,
                pd: AudioStreamPacketDescription::default(),
            };
            let mut abl = AudioBufferList {
                number_buffers: 1,
                buffers: [AudioBuffer {
                    number_channels: u32::from(AUDIO_CHANNELS),
                    data_byte_size: std::mem::size_of_val(pcm_out) as u32,
                    data: pcm_out.as_mut_ptr().cast(),
                }],
            };
            let mut out_frames: u32 = AUDIO_FRAME_SAMPLES as u32;
            // SAFETY: `self.conv`, `ctx`, and `abl` remain valid for the duration of the call.
            let st = unsafe {
                AudioConverterFillComplexBuffer(
                    self.conv,
                    decode_input_proc,
                    (&raw mut ctx).cast(),
                    &mut out_frames,
                    &mut abl,
                    std::ptr::null_mut(),
                )
            };
            if st != 0 && st != STATUS_MORE_INPUT {
                return Err(format!("AudioToolbox Opus decode failed (status={st})"));
            }
            Ok(out_frames as usize)
        }

        pub fn decode_frame(
            &mut self,
            packet: &[u8],
            pcm_out: &mut [f32],
        ) -> Result<usize, String> {
            self.run_decode(packet.as_ptr(), packet.len() as u32, pcm_out)
        }

        pub fn decode_plc(&mut self, pcm_out: &mut [f32]) -> Result<usize, String> {
            self.run_decode(std::ptr::null(), 0, pcm_out)
        }
    }

    impl Drop for NativeOpusDecoder {
        fn drop(&mut self) {
            if !self.conv.is_null() {
                // SAFETY: `self.conv` was created by `AudioConverterNew` and is disposed once.
                unsafe { AudioConverterDispose(self.conv) };
                self.conv = std::ptr::null_mut();
            }
        }
    }
}

/// 48 kHz stereo 2.5 ms low-delay Opus encoder (`OPUS_APPLICATION_RESTRICTED_LOWDELAY`).
pub struct OpusLowDelayEncoder {
    inner: platform_opus::NativeOpusEncoder,
}

impl OpusLowDelayEncoder {
    /// Construct a new 48 kHz stereo low-delay Opus encoder at `bitrate_bps`.
    ///
    /// # Errors
    /// Returns an error if the platform Opus library cannot be initialized.
    pub fn new(bitrate_bps: i32) -> Result<Self, String> {
        Ok(Self {
            inner: platform_opus::NativeOpusEncoder::new(bitrate_bps)?,
        })
    }

    /// Encode one 2.5 ms interleaved stereo `f32` frame (`240` floats = `120` stereo frames).
    ///
    /// # Errors
    /// Returns an error if `pcm_interleaved.len() != AUDIO_FRAME_FLOATS` or encoding fails.
    pub fn encode_frame(
        &mut self,
        pcm_interleaved: &[f32],
        out: &mut [u8],
    ) -> Result<usize, String> {
        if pcm_interleaved.len() != AUDIO_FRAME_FLOATS {
            return Err(format!(
                "expected {AUDIO_FRAME_FLOATS} stereo f32 samples (2.5 ms), got {}",
                pcm_interleaved.len()
            ));
        }
        if out.len() < 64 {
            return Err("Opus output buffer too small".to_owned());
        }
        self.inner.encode_frame(pcm_interleaved, out)
    }
}

/// 48 kHz stereo 2.5 ms Opus decoder with native Packet Loss Concealment (PLC).
pub struct OpusLowDelayDecoder {
    inner: platform_opus::NativeOpusDecoder,
}

impl OpusLowDelayDecoder {
    /// Construct a new 48 kHz stereo Opus decoder.
    ///
    /// # Errors
    /// Returns an error if the platform Opus library cannot be initialized.
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            inner: platform_opus::NativeOpusDecoder::new()?,
        })
    }

    /// Decode one Opus packet into interleaved stereo `f32` PCM (`pcm_out.len() >= AUDIO_FRAME_FLOATS`).
    /// Returns the number of decoded stereo frames (`<= 120`).
    ///
    /// # Errors
    /// Returns an error on invalid buffer size or decode error.
    pub fn decode_frame(&mut self, packet: &[u8], pcm_out: &mut [f32]) -> Result<usize, String> {
        if pcm_out.len() < AUDIO_FRAME_FLOATS {
            return Err(format!(
                "PCM output buffer {} < {AUDIO_FRAME_FLOATS}",
                pcm_out.len()
            ));
        }
        if packet.is_empty() || packet.len() > AUDIO_MAX_PACKET_BYTES {
            return Err(format!("invalid Opus packet length {}", packet.len()));
        }
        self.inner
            .decode_frame(packet, &mut pcm_out[..AUDIO_FRAME_FLOATS])
    }

    /// Synthesize one 2.5 ms concealment frame using Opus PLC when a datagram is lost.
    ///
    /// # Errors
    /// Returns an error on invalid buffer size or decoder error.
    pub fn decode_plc(&mut self, pcm_out: &mut [f32]) -> Result<usize, String> {
        if pcm_out.len() < AUDIO_FRAME_FLOATS {
            return Err(format!(
                "PCM output buffer {} < {AUDIO_FRAME_FLOATS}",
                pcm_out.len()
            ));
        }
        self.inner.decode_plc(&mut pcm_out[..AUDIO_FRAME_FLOATS])
    }
}

// ============================================================================
// Lock-Free SPSC Playout Ring with Jitter-Sized Target, Click-Free Fades &
// Treble-Safe Clock-Drift Micro-Resampling
// ============================================================================

/// Ring capacity in stereo frames (`8192` frames = `170.7 ms` @ 48 kHz; power of two).
const RING_CAPACITY_FRAMES: usize = 8192;
const RING_MASK: usize = RING_CAPACITY_FRAMES - 1;
/// Clean-LAN baseline target fill (`336` stereo frames = `7.0 ms` entry / `5.67 ms` mean: covers
/// worst-case two 128-frame OS callbacks during a single lost 2.5 ms packet with zero underruns).
const DEFAULT_TARGET_FILL_FRAMES: u32 = 336;
/// Maximum adaptive target fill under heavy Wi-Fi jitter (`1200` stereo frames = `25 ms`).
const MAX_TARGET_FILL_FRAMES: u32 = 1200;
/// Extra slack above `target` before trimming burst/sleep-wake backlog (`480` frames = `10 ms`).
const OVERFLOW_TRIM_MARGIN_FRAMES: usize = 480;
/// Minimum absolute overflow trim threshold (`960` frames = `20 ms`).
const OVERFLOW_TRIM_MIN_FRAMES: usize = 960;
/// Maximum clock-drift micro-resample skew (`±0.4%`, pitch-imperceptible).
const MAX_DRIFT_SKEW: f64 = 0.004;
/// Fade-in duration in stereo frames (`64` frames = `1.33 ms`) on resume/trim so steps never click.
const FADE_IN_FRAMES: u32 = 64;

/// Live diagnostic counters for [`AudioPlayoutBuffer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioPlayoutStats {
    pub queued_frames: usize,
    pub mean_queued_frames: u32,
    pub target_frames: u32,
    pub frames_pushed: u64,
    pub frames_played: u64,
    pub underruns: u64,
    pub overflow_trims: u64,
    pub plc_frames: u64,
    pub packets_dropped: u64,
}

/// Lock-free single-producer / single-consumer (SPSC) stereo `f32` audio playout ring designed
/// for real-time audio callbacks (`CoreAudio` / `PipeWire`): **zero mutexes, zero allocations**
/// on the consumer path, click-free fade-out/fade-in across underruns and trims, jitter-sized
/// adaptive fill target, and treble-preserving clock-drift compensation.
pub struct AudioPlayoutBuffer {
    /// Fixed heap storage (`RING_CAPACITY_FRAMES * 2` floats) indexed exclusively via SPSC atomics.
    buf: Box<[std::cell::UnsafeCell<f32>]>,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
    /// Fractional sub-sample phase in fixed-point Q16 (`0..65536`), mutated ONLY by consumer.
    read_frac_q16: AtomicU32,
    /// Previous played stereo sample for click-free fade-out across callbacks (consumer only).
    last_l_bits: AtomicU32,
    last_r_bits: AtomicU32,
    /// Remaining linear fade-in frames (`0..=FADE_IN_FRAMES`, consumer only) on resume / trim.
    fade_in_rem: AtomicU32,
    /// Current adaptive target buffer depth in stereo frames (`288..=1200`).
    target_frames: AtomicU32,
    /// Dynamic jitter floor updated by producer (`AudioJitterFeeder`) from measured packet jitter.
    jitter_floor_frames: AtomicU32,
    /// Smooth clean-callback counter to relax adaptive target back toward `jitter_floor_frames`.
    clean_callbacks: AtomicU32,
    /// Mute flag (`true` outputs silence without counting underruns or ratcheting target).
    muted: AtomicBool,
    /// Primed flag (`false` until `>= target` initially buffered so playback starts cleanly).
    primed: AtomicBool,
    /// Running sum & count of observed ring depth at each consumer callback for true mean latency.
    queued_sum: AtomicU64,
    callback_count: AtomicU64,
    frames_pushed: AtomicU64,
    frames_played: AtomicU64,
    underruns: AtomicU64,
    overflow_trims: AtomicU64,
    plc_frames: AtomicU64,
    packets_dropped: AtomicU64,
}

// SAFETY: SPSC protocol guarantees the producer writes exclusively to indices `[write_pos..]`
// before releasing `write_pos`, and the consumer reads exclusively from `[read_pos..write_pos)`
// after acquiring `write_pos` and before releasing `read_pos`.
unsafe impl Send for AudioPlayoutBuffer {}
// SAFETY: Shared across exactly one producer thread and one real-time audio consumer callback.
unsafe impl Sync for AudioPlayoutBuffer {}

impl AudioPlayoutBuffer {
    /// Allocate a fresh lock-free stereo playout buffer with a `6.0 ms` clean-LAN initial target.
    #[must_use]
    pub fn new() -> Arc<Self> {
        let mut v = Vec::with_capacity(RING_CAPACITY_FRAMES * 2);
        for _ in 0..(RING_CAPACITY_FRAMES * 2) {
            v.push(std::cell::UnsafeCell::new(0.0));
        }
        Arc::new(Self {
            buf: v.into_boxed_slice(),
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
            read_frac_q16: AtomicU32::new(0),
            last_l_bits: AtomicU32::new(0),
            last_r_bits: AtomicU32::new(0),
            fade_in_rem: AtomicU32::new(FADE_IN_FRAMES),
            target_frames: AtomicU32::new(DEFAULT_TARGET_FILL_FRAMES),
            jitter_floor_frames: AtomicU32::new(DEFAULT_TARGET_FILL_FRAMES),
            clean_callbacks: AtomicU32::new(0),
            muted: AtomicBool::new(false),
            primed: AtomicBool::new(false),
            queued_sum: AtomicU64::new(0),
            callback_count: AtomicU64::new(0),
            frames_pushed: AtomicU64::new(0),
            frames_played: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            overflow_trims: AtomicU64::new(0),
            plc_frames: AtomicU64::new(0),
            packets_dropped: AtomicU64::new(0),
        })
    }

    /// Enable or disable local mute (drains cleanly at 0.0 amplitude without ratcheting target).
    pub fn set_muted(&self, muted: bool) {
        let prev = self.muted.swap(muted, Ordering::AcqRel);
        if prev && !muted {
            self.fade_in_rem.store(FADE_IN_FRAMES, Ordering::Relaxed);
        }
    }

    /// Whether local playout is muted.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Producer hint: update the jitter-derived minimum target depth (`frames`).
    pub fn set_jitter_floor_frames(&self, floor: u32) {
        let clamped = floor.clamp(DEFAULT_TARGET_FILL_FRAMES, MAX_TARGET_FILL_FRAMES);
        self.jitter_floor_frames.store(clamped, Ordering::Relaxed);
    }

    /// Snapshot current lock-free telemetry counters.
    #[must_use]
    pub fn stats(&self) -> AudioPlayoutStats {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        let cbs = self.callback_count.load(Ordering::Relaxed);
        let mean_q = self
            .queued_sum
            .load(Ordering::Relaxed)
            .checked_div(cbs)
            .map_or(w.wrapping_sub(r) as u32, |v| v as u32);
        AudioPlayoutStats {
            queued_frames: w.wrapping_sub(r),
            mean_queued_frames: mean_q,
            target_frames: self.target_frames.load(Ordering::Relaxed),
            frames_pushed: self.frames_pushed.load(Ordering::Relaxed),
            frames_played: self.frames_played.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            overflow_trims: self.overflow_trims.load(Ordering::Relaxed),
            plc_frames: self.plc_frames.load(Ordering::Relaxed),
            packets_dropped: self.packets_dropped.load(Ordering::Relaxed),
        }
    }

    /// Producer-only: push interleaved stereo `f32` samples (`samples.len() == frames * 2`).
    pub fn push_interleaved(&self, samples: &[f32]) {
        let frames = samples.len() / 2;
        if frames == 0 {
            return;
        }
        let r = self.read_pos.load(Ordering::Acquire);
        let mut w = self.write_pos.load(Ordering::Relaxed);
        let avail = w.wrapping_sub(r);
        let free = RING_CAPACITY_FRAMES.saturating_sub(avail + 1);
        let to_write = frames.min(free);
        if to_write < frames {
            self.packets_dropped.fetch_add(1, Ordering::Relaxed);
        }
        for i in 0..to_write {
            let slot = (w & RING_MASK) * 2;
            // SAFETY: SPSC producer exclusively owns `[w..r+CAP)` before publishing `write_pos`.
            unsafe {
                *self.buf[slot].get() = samples[i * 2];
                *self.buf[slot + 1].get() = samples[i * 2 + 1];
            }
            w = w.wrapping_add(1);
        }
        self.write_pos.store(w, Ordering::Release);
        self.frames_pushed
            .fetch_add(to_write as u64, Ordering::Relaxed);
    }

    /// Consumer-only (real-time audio callback safe: zero locks, zero allocations):
    /// fill `out_interleaved` (`out_frames * 2` floats) with click-free, clock-drift-compensated
    /// stereo audio.
    pub fn read_interleaved_rt(&self, out_interleaved: &mut [f32]) {
        let out_frames = out_interleaved.len() / 2;
        if out_frames == 0 {
            return;
        }
        let muted = self.muted.load(Ordering::Acquire);
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let mut avail = w.wrapping_sub(r);
        let mut last_l = f32::from_bits(self.last_l_bits.load(Ordering::Relaxed));
        let mut last_r = f32::from_bits(self.last_r_bits.load(Ordering::Relaxed));

        let cb_floor = (out_frames + AUDIO_FRAME_SAMPLES).min(MAX_TARGET_FILL_FRAMES as usize);
        let j_floor = self.jitter_floor_frames.load(Ordering::Relaxed) as usize;
        let floor = cb_floor.max(j_floor).min(MAX_TARGET_FILL_FRAMES as usize);
        let target = (self.target_frames.load(Ordering::Relaxed) as usize).max(floor);

        // When muted, smoothly decay to zero and keep draining any leftover frames without
        // counting underruns or ratcheting target_frames (D-lat-4).
        if muted {
            if avail > 0 {
                r = r.wrapping_add(avail.min(out_frames));
                self.read_pos.store(r, Ordering::Release);
            }
            for i in 0..out_frames {
                last_l *= 0.92;
                last_r *= 0.92;
                if last_l.abs() < 1e-6 {
                    last_l = 0.0;
                }
                if last_r.abs() < 1e-6 {
                    last_r = 0.0;
                }
                out_interleaved[i * 2] = last_l;
                out_interleaved[i * 2 + 1] = last_r;
            }
            self.last_l_bits.store(last_l.to_bits(), Ordering::Relaxed);
            self.last_r_bits.store(last_r.to_bits(), Ordering::Relaxed);
            self.frames_played
                .fetch_add(out_frames as u64, Ordering::Relaxed);
            return;
        }

        if !self.primed.load(Ordering::Relaxed) {
            if avail < target {
                // Carry exponential fade smoothly across callbacks instead of hard-stepping to 0.0!
                for i in 0..out_frames {
                    last_l *= 0.94;
                    last_r *= 0.94;
                    if last_l.abs() < 1e-6 {
                        last_l = 0.0;
                    }
                    if last_r.abs() < 1e-6 {
                        last_r = 0.0;
                    }
                    out_interleaved[i * 2] = last_l;
                    out_interleaved[i * 2 + 1] = last_r;
                }
                self.last_l_bits.store(last_l.to_bits(), Ordering::Relaxed);
                self.last_r_bits.store(last_r.to_bits(), Ordering::Relaxed);
                return;
            }
            self.primed.store(true, Ordering::Relaxed);
            // Trim any startup/re-prime socket backlog directly to `target` BEFORE audio starts
            // fading in so sessions never sit at 20-30 ms waiting seconds for 0.4% drift skew!
            if avail > target {
                let skip = avail - target;
                r = r.wrapping_add(skip);
                avail = target;
            }
            self.fade_in_rem.store(FADE_IN_FRAMES, Ordering::Relaxed);
        }

        // Hard overflow trim (e.g. Wi-Fi stall or sleep-wake burst) with smooth fade-in.
        let trim_threshold = (target + OVERFLOW_TRIM_MARGIN_FRAMES).max(OVERFLOW_TRIM_MIN_FRAMES);
        if avail > trim_threshold {
            let skip = avail.saturating_sub(target);
            r = r.wrapping_add(skip);
            avail = w.wrapping_sub(r);
            self.overflow_trims.fetch_add(1, Ordering::Relaxed);
            self.fade_in_rem.store(FADE_IN_FRAMES, Ordering::Relaxed);
        }

        // True midpoint ring depth across this callback (`avail` at entry -> `avail - out_frames` at exit).
        let mid_avail = avail.saturating_sub(out_frames / 2);
        self.queued_sum
            .fetch_add(mid_avail as u64, Ordering::Relaxed);
        self.callback_count.fetch_add(1, Ordering::Relaxed);

        // Gentle proportional clock-drift skew (±0.4% max). Inside a narrow deadband near target,
        // snap fractional phase gently back to 0.0 so steady-state audio runs at exact 1:1
        // passthrough with zero linear-interpolation treble cut (J2).
        let err = (avail as f64) - (target as f64);
        let raw_skew = (err * 0.000_015).clamp(-MAX_DRIFT_SKEW, MAX_DRIFT_SKEW);
        let mut frac = f64::from(self.read_frac_q16.load(Ordering::Relaxed)) / 65536.0;
        let step = if raw_skew.abs() < 0.000_25 {
            if frac > 0.0 && frac < 0.5 {
                1.0 - (frac / 64.0).min(0.003)
            } else if frac >= 0.5 {
                1.0 + ((1.0 - frac) / 64.0).min(0.003)
            } else {
                1.0
            }
        } else {
            1.0 + raw_skew
        };

        let mut fade_rem = self.fade_in_rem.load(Ordering::Relaxed);
        let mut had_underrun = false;

        for i in 0..out_frames {
            let cur_avail = w.wrapping_sub(r);
            if cur_avail >= 2 {
                let idx0 = (r & RING_MASK) * 2;
                let (mut l, mut rr) = if frac < 1e-4 {
                    // Exact 1:1 passthrough — zero treble roll-off!
                    // SAFETY: `cur_avail >= 2` guarantees `r` was published before `w`.
                    unsafe { (*self.buf[idx0].get(), *self.buf[idx0 + 1].get()) }
                } else {
                    let idx1 = (r.wrapping_add(1) & RING_MASK) * 2;
                    // SAFETY: `cur_avail >= 2` guarantees both `r` and `r + 1` were published.
                    let (l0, r0, l1, r1) = unsafe {
                        (
                            *self.buf[idx0].get(),
                            *self.buf[idx0 + 1].get(),
                            *self.buf[idx1].get(),
                            *self.buf[idx1 + 1].get(),
                        )
                    };
                    let t = frac as f32;
                    (l0 + (l1 - l0) * t, r0 + (r1 - r0) * t)
                };

                if fade_rem > 0 {
                    let gain = (FADE_IN_FRAMES - fade_rem + 1) as f32 / (FADE_IN_FRAMES as f32);
                    // Crossfade smoothly from `last_l/last_r` into the new signal (zero click!).
                    l = last_l * (1.0 - gain) + l * gain;
                    rr = last_r * (1.0 - gain) + rr * gain;
                    fade_rem -= 1;
                }
                last_l = l;
                last_r = rr;
                out_interleaved[i * 2] = last_l;
                out_interleaved[i * 2 + 1] = last_r;

                frac += step;
                if raw_skew.abs() < 0.000_25 && (frac - 1.0).abs() < 0.005 {
                    frac = 1.0;
                }
                let adv = frac.floor() as usize;
                if adv > 0 {
                    r = r.wrapping_add(adv.min(cur_avail - 1));
                    frac -= adv as f64;
                }
            } else {
                // Smooth fade-to-zero on underrun (no click/pop!).
                had_underrun = true;
                last_l *= 0.94;
                last_r *= 0.94;
                out_interleaved[i * 2] = last_l;
                out_interleaved[i * 2 + 1] = last_r;
            }
        }

        self.read_pos.store(r, Ordering::Release);
        self.read_frac_q16.store(
            (frac.clamp(0.0, 0.999_98) * 65536.0) as u32,
            Ordering::Relaxed,
        );
        self.last_l_bits.store(last_l.to_bits(), Ordering::Relaxed);
        self.last_r_bits.store(last_r.to_bits(), Ordering::Relaxed);
        self.fade_in_rem.store(fade_rem, Ordering::Relaxed);
        self.frames_played
            .fetch_add(out_frames as u64, Ordering::Relaxed);

        if had_underrun {
            self.underruns.fetch_add(1, Ordering::Relaxed);
            self.clean_callbacks.store(0, Ordering::Relaxed);
            self.primed.store(false, Ordering::Relaxed);
            let cur = self.target_frames.load(Ordering::Relaxed).max(floor as u32);
            let next = (cur + AUDIO_FRAME_SAMPLES as u32).min(MAX_TARGET_FILL_FRAMES);
            self.target_frames.store(next, Ordering::Relaxed);
        } else {
            let clean = self.clean_callbacks.fetch_add(1, Ordering::Relaxed) + 1;
            // After ~2.0 s of clean callbacks, relax target gently back toward jitter floor.
            let relax_every = ((AUDIO_SAMPLE_RATE as usize * 2) / out_frames.max(1)) as u32;
            if clean >= relax_every.max(100) {
                self.clean_callbacks.store(0, Ordering::Relaxed);
                let cur = self.target_frames.load(Ordering::Relaxed);
                let fl = floor as u32;
                if cur > fl {
                    self.target_frames
                        .store(cur.saturating_sub(60).max(fl), Ordering::Relaxed);
                }
            }
        }
    }

    pub(crate) fn record_plc_frame(&self) {
        self.plc_frames.fetch_add(1, Ordering::Relaxed);
    }
}

/// Producer-side immediate-PLC Opus decoder + arrival-jitter estimator feeding [`AudioPlayoutBuffer`].
///
/// On a single QUIC datagram path, packet loss happens far more often than reordering; concealing
/// gaps **immediately** upon seeing `seq > expected` eliminates the ~10 ms hold-off stall that
/// otherwise drains tight (< 10 ms) playout buffers into underrun clicks (D1).
pub struct AudioJitterFeeder {
    decoder: OpusLowDelayDecoder,
    playout: Arc<AudioPlayoutBuffer>,
    next_seq: Option<u32>,
    last_arrival: Option<Instant>,
    rx_count: u64,
    jitter_us_ewma: f64,
    peak_late_us: f64,
    pcm_scratch: Vec<f32>,
}

impl AudioJitterFeeder {
    /// Construct a new Opus immediate-PLC feeder attached to `playout`.
    ///
    /// # Errors
    /// Returns an error if the platform Opus decoder fails to initialize.
    pub fn new(playout: Arc<AudioPlayoutBuffer>) -> Result<Self, String> {
        Ok(Self {
            decoder: OpusLowDelayDecoder::new()?,
            playout,
            next_seq: None,
            last_arrival: None,
            rx_count: 0,
            jitter_us_ewma: 0.0,
            peak_late_us: 0.0,
            pcm_scratch: vec![0.0; AUDIO_FRAME_FLOATS],
        })
    }

    /// Feed one incoming `DeskRtDatagram::AudioOpus` packet, updating arrival-jitter telemetry,
    /// concealing any short sequence gap (`1..=3`) immediately via Opus PLC, and pushing decoded
    /// stereo PCM into the lock-free playout ring.
    pub fn on_opus_packet(&mut self, seq: u32, payload: &[u8]) {
        self.on_opus_packet_at(seq, payload, Instant::now());
    }

    /// Deterministic timestamped variant (also used by simulated-time tests).
    pub fn on_opus_packet_at(&mut self, seq: u32, payload: &[u8], now: Instant) {
        if payload.is_empty() || payload.len() > AUDIO_MAX_PACKET_BYTES {
            return;
        }
        self.rx_count += 1;
        let Some(expected) = self.next_seq else {
            self.last_arrival = Some(now);
            self.decode_and_push(payload);
            self.next_seq = Some(seq.wrapping_add(1));
            return;
        };

        let delta = seq.wrapping_sub(expected) as i32;
        if delta < 0 {
            // Late packet already concealed/played — drop cleanly.
            self.playout.packets_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // Update steady-state jitter & positive-lateness envelope after the first 16 startup
        // packets (ignoring initial socket burst drain while OS audio hardware opens).
        if let Some(prev_at) = self.last_arrival {
            if self.rx_count > 16 {
                let expected_us = (u64::from((delta + 1) as u32)) * AUDIO_FRAME_US;
                let actual_us = now.saturating_duration_since(prev_at).as_micros() as u64;
                let diff_us = actual_us.abs_diff(expected_us).min(15_000) as f64;
                self.jitter_us_ewma += (diff_us - self.jitter_us_ewma) / 16.0;

                // Positive lateness (a packet arriving late) is what drains the ring; track it
                // with fast attack and slow decay (~1.5 s half-life) capped at 6.5 ms so steady
                // Wi-Fi p99 bursts stay glitch-free without a single 15 ms outlier pegging the
                // ring at 20+ ms for seconds.
                let late_us = actual_us.saturating_sub(expected_us).min(6_500) as f64;
                if late_us > self.peak_late_us {
                    self.peak_late_us = late_us;
                } else {
                    self.peak_late_us *= 0.996;
                }
                let margin_us = (self.jitter_us_ewma * 2.5).max(self.peak_late_us * 1.1);
                let jitter_frames =
                    (margin_us * f64::from(AUDIO_SAMPLE_RATE) / 1_000_000.0).ceil() as u32;
                let floor =
                    (128 + jitter_frames).clamp(DEFAULT_TARGET_FILL_FRAMES, MAX_TARGET_FILL_FRAMES);
                self.playout.set_jitter_floor_frames(floor);
            }
        }
        self.last_arrival = Some(now);

        if delta == 0 {
            self.decode_and_push(payload);
            self.next_seq = Some(seq.wrapping_add(1));
            return;
        }

        // Large jump (e.g. unmute or reconnect) -> resync immediately without PLC flood.
        if delta > 4 {
            self.decode_and_push(payload);
            self.next_seq = Some(seq.wrapping_add(1));
            return;
        }

        // Short loss (`1..=4` packets): conceal missing frames IMMEDIATELY with Opus PLC so the
        // tight playout ring NEVER drains waiting on a future packet (fixes D1!).
        let plc_count = (delta as usize).min(3);
        for _ in 0..plc_count {
            self.conceal_and_push();
        }
        self.decode_and_push(payload);
        self.next_seq = Some(seq.wrapping_add(1));
    }

    fn decode_and_push(&mut self, payload: &[u8]) {
        if let Ok(frames) = self.decoder.decode_frame(payload, &mut self.pcm_scratch) {
            if frames > 0 {
                self.playout
                    .push_interleaved(&self.pcm_scratch[..frames * 2]);
            }
        }
    }

    fn conceal_and_push(&mut self) {
        if let Ok(frames) = self.decoder.decode_plc(&mut self.pcm_scratch) {
            if frames > 0 {
                self.playout
                    .push_interleaved(&self.pcm_scratch[..frames * 2]);
                self.playout.record_plc_frame();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn base64_roundtrip_and_cap_enforced() {
        for raw in [
            &b""[..],
            b"a",
            b"ab",
            b"abc",
            b"hello world!",
            &[0u8, 255, 128, 64, 1],
        ] {
            let enc = base64_encode(raw);
            let dec = base64_decode_bounded(&enc, 64).expect("decode");
            assert_eq!(dec, raw);
        }
        let big = base64_encode(&[0xAB; 128]);
        assert!(base64_decode_bounded(&big, 64).is_err());
    }

    #[test]
    fn opus_2_5ms_low_delay_roundtrip_and_plc() {
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("opus encoder");
        let mut dec = OpusLowDelayDecoder::new().expect("opus decoder");

        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; AUDIO_MAX_PACKET_BYTES];
        let mut pcm_out = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut sample_idx = 0usize;
        let mut last_pkt_len = 0usize;
        let mut last_peak = 0.0f32;

        for _ in 0..30 {
            for i in 0..AUDIO_FRAME_SAMPLES {
                let t = (sample_idx as f32) / (AUDIO_SAMPLE_RATE as f32);
                let s = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                pcm_in[i * 2] = s;
                pcm_in[i * 2 + 1] = s;
                sample_idx += 1;
            }
            let nbytes = enc.encode_frame(&pcm_in, &mut pkt).expect("encode");
            assert!(nbytes > 0 && nbytes < 256, "unexpected Opus size {nbytes}");
            last_pkt_len = nbytes;
            let frames = dec
                .decode_frame(&pkt[..nbytes], &mut pcm_out)
                .expect("decode");
            if frames > 0 {
                last_peak = pcm_out[..frames * 2]
                    .iter()
                    .map(|x| x.abs())
                    .fold(0.0f32, f32::max);
            }
        }
        assert!(
            last_pkt_len <= 128,
            "2.5 ms 160 kbps pkt too large: {last_pkt_len}"
        );
        assert!(
            (last_peak - 0.5).abs() < 0.12,
            "expected ~0.5 sine peak, got {last_peak}"
        );

        // Verify 2.5 ms PLC produces finite non-zero continuation without NaN or clipping.
        let plc_frames = dec.decode_plc(&mut pcm_out).expect("plc");
        assert_eq!(plc_frames, AUDIO_FRAME_SAMPLES);
        assert!(pcm_out.iter().all(|x| x.is_finite() && x.abs() <= 1.2));
        let plc_peak = pcm_out.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
        assert!(plc_peak > 0.1, "PLC output unexpectedly silent: {plc_peak}");
    }

    /// D1 fix-proving simulated-time test: drives `AudioJitterFeeder` + `AudioPlayoutBuffer`
    /// with 2.5 ms Opus packets (440 Hz @ 0.5 amp) and 128-frame CoreAudio-sized output callbacks,
    /// drops seq 300, and asserts ZERO underruns, exactly 1 PLC frame, and zero audible clicks
    /// (`max_sample_step < 0.06` across the entire run).
    #[test]
    fn single_lost_packet_causes_zero_underruns_and_zero_clicks_in_simulation() {
        let playout = AudioPlayoutBuffer::new();
        let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");

        let t0 = Instant::now();
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut out_cb = vec![0.0f32; 128 * 2];

        let mut next_pkt_sample: u64 = 0;
        let mut next_cb_sample: u64 = 128;
        let mut seq: u32 = 0;
        let mut sample_idx: usize = 0;
        let mut prev_l: f32 = 0.0;
        let mut max_step_after_warmup: f32 = 0.0;

        while seq < 500 {
            if next_pkt_sample <= next_cb_sample {
                for i in 0..AUDIO_FRAME_SAMPLES {
                    let t = (sample_idx as f32) / (AUDIO_SAMPLE_RATE as f32);
                    let s = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                    pcm_in[i * 2] = s;
                    pcm_in[i * 2 + 1] = s;
                    sample_idx += 1;
                }
                let n = enc.encode_frame(&pcm_in, &mut pkt).expect("encode");
                let now = t0 + Duration::from_micros(next_pkt_sample * 1_000_000 / 48_000);
                // Drop exactly one packet (seq 300)!
                if seq != 300 {
                    feeder.on_opus_packet_at(seq, &pkt[..n], now);
                }
                seq += 1;
                next_pkt_sample += AUDIO_FRAME_SAMPLES as u64;
            } else {
                playout.read_interleaved_rt(&mut out_cb);
                for f in 0..128 {
                    let l = out_cb[f * 2];
                    if seq > 40 {
                        let step = (l - prev_l).abs();
                        if step > max_step_after_warmup {
                            max_step_after_warmup = step;
                        }
                    }
                    prev_l = l;
                }
                next_cb_sample += 128;
            }
        }

        let st = playout.stats();
        assert_eq!(
            st.underruns, 0,
            "single lost packet caused underrun! stats={st:?}"
        );
        assert_eq!(st.plc_frames, 1, "expected 1 PLC frame for seq 300");
        assert!(
            max_step_after_warmup < 0.06,
            "audible click step {max_step_after_warmup:.4} exceeded 0.06 threshold"
        );
    }

    #[test]
    fn playout_buffer_underrun_and_resume_fade_prevents_hard_clicks_and_mute_does_not_ratchet() {
        let buf = AudioPlayoutBuffer::new();
        let block = vec![0.4f32; AUDIO_FRAME_FLOATS];
        let mut out = vec![0.0f32; 128 * 2];

        for _ in 0..4 {
            buf.push_interleaved(&block);
        }
        buf.read_interleaved_rt(&mut out);

        // Muting and draining empty callbacks must NOT count as underruns or ratchet target.
        let before_target = buf.stats().target_frames;
        buf.set_muted(true);
        for _ in 0..10 {
            buf.read_interleaved_rt(&mut out);
        }
        assert_eq!(buf.stats().underruns, 0);
        assert_eq!(buf.stats().target_frames, before_target);
        buf.set_muted(false);

        // Force a real underrun while unmuted, then resume: verify smooth fade-out AND fade-in
        // without any sudden step > 0.06!
        for _ in 0..5 {
            buf.push_interleaved(&block);
        }
        buf.read_interleaved_rt(&mut out);
        let mut prev = out[127 * 2];
        let mut max_step = 0.0f32;
        for _ in 0..8 {
            buf.read_interleaved_rt(&mut out);
            for f in 0..128 {
                let s = out[f * 2];
                max_step = max_step.max((s - prev).abs());
                prev = s;
            }
        }
        assert!(buf.stats().underruns > 0);
        // Push fresh frames to resume playback and verify fade-in has no hard jump.
        for _ in 0..6 {
            buf.push_interleaved(&block);
        }
        buf.read_interleaved_rt(&mut out);
        for f in 0..128 {
            let s = out[f * 2];
            max_step = max_step.max((s - prev).abs());
            prev = s;
        }
        assert!(
            max_step < 0.06,
            "underrun/resume produced click step {max_step:.4}"
        );

        // Startup socket backlog (> 1000 frames queued while audio device opens) must trim
        // immediately down to `target` on prime rather than lingering at 20+ ms for seconds.
        let fresh = AudioPlayoutBuffer::new();
        for _ in 0..12 {
            fresh.push_interleaved(&block);
        }
        assert_eq!(fresh.stats().queued_frames, 12 * AUDIO_FRAME_SAMPLES);
        fresh.read_interleaved_rt(&mut out);
        assert!(
            fresh.stats().queued_frames <= DEFAULT_TARGET_FILL_FRAMES as usize,
            "prime must trim startup backlog to target, got {} queued",
            fresh.stats().queued_frames
        );
    }
}
