//! Shared macOS `CoreAudio` / `AudioToolbox` C ABI structs and constants (`#[cfg(target_os = "macos")]`)
//! reused by both `audio::opus_macos` (`AudioConverter`) and `audio_out` (`AudioUnit`).

use std::ffi::c_void;

use crate::audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};

pub(crate) const FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
pub(crate) const FLAG_IS_FLOAT: u32 = 1 << 0;
pub(crate) const FLAG_IS_PACKED: u32 = 1 << 3;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct AudioStreamBasicDescription {
    pub(crate) sample_rate: f64,
    pub(crate) format_id: u32,
    pub(crate) format_flags: u32,
    pub(crate) bytes_per_packet: u32,
    pub(crate) frames_per_packet: u32,
    pub(crate) bytes_per_frame: u32,
    pub(crate) channels_per_frame: u32,
    pub(crate) bits_per_channel: u32,
    pub(crate) reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct AudioBuffer {
    pub(crate) number_channels: u32,
    pub(crate) data_byte_size: u32,
    pub(crate) data: *mut c_void,
}

#[repr(C)]
pub(crate) struct AudioBufferList {
    pub(crate) number_buffers: u32,
    pub(crate) buffers: [AudioBuffer; 1],
}

/// Canonical 48 kHz interleaved stereo `f32` `AudioStreamBasicDescription`.
#[must_use]
pub(crate) fn pcm_asbd() -> AudioStreamBasicDescription {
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
