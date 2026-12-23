//! Ultra-low-latency 2.5 ms (`120`-sample) stereo 48 kHz Opus audio codec, lock-free SPSC
//! playout ring with jitter-sized adaptive buffering & treble-safe clock-drift micro-resampling,
//! and macOS real-time QoS helper.
//!
//! Codec backends (zero external crates, Hardened Runtime compliant):
//! - **Linux:** `dlopen("libopus.so.0")` (`OPUS_APPLICATION_RESTRICTED_LOWDELAY`, CELT-only,
//!   2.5 ms lookahead, native Opus PLC on lost packets).
//! - **macOS:** built-in Apple `AudioToolbox.framework` (`AudioConverter` with `kAudioFormatOpus`
//!   at 48 kHz stereo 120-sample frames + native PLC — zero Homebrew dylibs, passes macOS Hardened
//!   Runtime Library Validation inside signed `.app` bundles).

#[cfg(target_os = "linux")]
mod opus_linux;
#[cfg(target_os = "macos")]
mod opus_macos;
mod playout;

#[cfg(target_os = "linux")]
use opus_linux as platform_opus;
#[cfg(target_os = "macos")]
use opus_macos as platform_opus;

pub use playout::{AudioJitterFeeder, AudioPlayoutBuffer, AudioPlayoutStats};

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

/// Boost the current audio worker thread's OS scheduling QoS on macOS
/// (`QOS_CLASS_USER_INTERACTIVE`) to minimize scheduler wakeup jitter on 2.5 ms datagrams.
/// No-op on non-macOS hosts.
pub fn boost_audio_thread_qos() {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        // SAFETY: Setting the current thread's QoS class has no pointer or memory preconditions.
        let _ = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
    }
}

/// Encode raw bytes to standard Base64 (RFC 4648) via [`agent_wire::base64`].
#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
    agent_wire::base64::encode(input)
}

/// Decode standard Base64 (RFC 4648) via [`agent_wire::base64`], enforcing `max_out_bytes`
/// before full allocation.
///
/// # Errors
/// Returns an error on malformed Base64 or if the decoded payload exceeds `max_out_bytes`.
pub fn base64_decode_bounded(input: &str, max_out_bytes: usize) -> Result<Vec<u8>, String> {
    agent_wire::base64::decode_bounded(input, max_out_bytes).map_err(|e| e.to_string())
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

#[cfg(test)]
mod tests {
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
}
