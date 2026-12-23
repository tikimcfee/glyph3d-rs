//! Linux `dlopen("libopus.so.0")` low-delay 2.5 ms Opus encoder/decoder backend.

use std::ffi::{c_int, c_void};
use std::sync::OnceLock;

use crate::linux_cuda::DynLib;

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
type FnEncodeFloat = unsafe extern "C" fn(*mut c_void, *const f32, c_int, *mut u8, c_int) -> c_int;
type FnEncoderDestroy = unsafe extern "C" fn(*mut c_void);
type FnDecoderCreate = unsafe extern "C" fn(c_int, c_int, *mut c_int) -> *mut c_void;
type FnDecodeFloat =
    unsafe extern "C" fn(*mut c_void, *const u8, c_int, *mut f32, c_int, c_int) -> c_int;
type FnDecoderDestroy = unsafe extern "C" fn(*mut c_void);

struct OpusLib {
    _lib: DynLib,
    encoder_create: FnEncoderCreate,
    encoder_ctl: FnEncoderCtl,
    encode_float: FnEncodeFloat,
    encoder_destroy: FnEncoderDestroy,
    decoder_create: FnDecoderCreate,
    decode_float: FnDecodeFloat,
    decoder_destroy: FnDecoderDestroy,
}

fn load_opus_lib() -> Result<&'static OpusLib, String> {
    static LIB: OnceLock<Result<OpusLib, String>> = OnceLock::new();
    LIB.get_or_init(|| {
        let lib = DynLib::open_first_persistent(
            &[c"libopus.so.0", c"libopus.so"],
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        )
        .map_err(|e| format!("failed to dlopen libopus.so.0 (install opus): {e}"))?;
        // SAFETY: symbol signatures match `opus/opus.h` C ABI on Linux x86_64/aarch64.
        unsafe {
            Ok(OpusLib {
                encoder_create: std::mem::transmute::<*mut c_void, FnEncoderCreate>(
                    lib.symbol(c"opus_encoder_create")?,
                ),
                encoder_ctl: std::mem::transmute::<*mut c_void, FnEncoderCtl>(
                    lib.symbol(c"opus_encoder_ctl")?,
                ),
                encode_float: std::mem::transmute::<*mut c_void, FnEncodeFloat>(
                    lib.symbol(c"opus_encode_float")?,
                ),
                encoder_destroy: std::mem::transmute::<*mut c_void, FnEncoderDestroy>(
                    lib.symbol(c"opus_encoder_destroy")?,
                ),
                decoder_create: std::mem::transmute::<*mut c_void, FnDecoderCreate>(
                    lib.symbol(c"opus_decoder_create")?,
                ),
                decode_float: std::mem::transmute::<*mut c_void, FnDecodeFloat>(
                    lib.symbol(c"opus_decode_float")?,
                ),
                decoder_destroy: std::mem::transmute::<*mut c_void, FnDecoderDestroy>(
                    lib.symbol(c"opus_decoder_destroy")?,
                ),
                _lib: lib,
            })
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

pub(super) struct NativeOpusEncoder {
    lib: &'static OpusLib,
    raw: *mut c_void,
}

// SAFETY: each `OpusEncoder` instance is exclusively owned by `&mut self` (no shared mutation).
unsafe impl Send for NativeOpusEncoder {}

impl NativeOpusEncoder {
    pub(super) fn new(bitrate_bps: i32) -> Result<Self, String> {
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

    pub(super) fn encode_frame(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize, String> {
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

pub(super) struct NativeOpusDecoder {
    lib: &'static OpusLib,
    raw: *mut c_void,
}

// SAFETY: each `OpusDecoder` instance is exclusively owned by `&mut self`.
unsafe impl Send for NativeOpusDecoder {}

impl NativeOpusDecoder {
    pub(super) fn new() -> Result<Self, String> {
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

    pub(super) fn decode_frame(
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

    pub(super) fn decode_plc(&mut self, pcm_out: &mut [f32]) -> Result<usize, String> {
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
