//! macOS built-in `AudioToolbox.framework` low-delay 2.5 ms Opus encoder/decoder backend.

use std::ffi::c_void;

use crate::apple_audio_ffi::{pcm_asbd, AudioBuffer, AudioBufferList, AudioStreamBasicDescription};

use super::{AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE};

const FORMAT_OPUS: u32 = u32::from_be_bytes(*b"opus");
const PROP_PRIME_METHOD: u32 = u32::from_be_bytes(*b"prmm");
const PROP_ENCODE_BITRATE: u32 = u32::from_be_bytes(*b"brat");
const PRIME_METHOD_NONE: u32 = 2;
/// Custom non-zero status telling `AudioConverterFillComplexBuffer` "need more input (not EOF)".
const STATUS_MORE_INPUT: i32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AudioStreamPacketDescription {
    start_offset: i64,
    variable_frames_in_packet: u32,
    data_byte_size: u32,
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

pub(super) struct NativeOpusEncoder {
    conv: *mut c_void,
}

// SAFETY: `AudioConverterRef` is owned exclusively by `&mut self`.
unsafe impl Send for NativeOpusEncoder {}

impl NativeOpusEncoder {
    pub(super) fn new(bitrate_bps: i32) -> Result<Self, String> {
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

    pub(super) fn encode_frame(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize, String> {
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

pub(super) struct NativeOpusDecoder {
    conv: *mut c_void,
}

// SAFETY: `AudioConverterRef` is owned exclusively by `&mut self`.
unsafe impl Send for NativeOpusDecoder {}

impl NativeOpusDecoder {
    pub(super) fn new() -> Result<Self, String> {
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

    pub(super) fn decode_frame(
        &mut self,
        packet: &[u8],
        pcm_out: &mut [f32],
    ) -> Result<usize, String> {
        self.run_decode(packet.as_ptr(), packet.len() as u32, pcm_out)
    }

    pub(super) fn decode_plc(&mut self, pcm_out: &mut [f32]) -> Result<usize, String> {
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
