//! Past-Stage-Bug Exam #5 (Sequence Wraparound & Reset Direction) verification suite for
//! `glyph-media`.
//!
//! Guards real `glyph-media` production types directly (`MediaGopSender`, `MediaGopReceiver`,
//! `GopStreamHeader`, `AccessUnitHeader`, `encode_gop_stream_new`/`parse_gop_stream_new`,
//! `encode_au`/`parse_au`, `DeskRtDatagram`, `PairedControlMsg`, `write_ctrl_msg`/`read_ctrl_msg`,
//! `PliRateLimiter`, `CustomFleetCodec`, `RawBgraCodec`, and `agent_dp_wire::DataFrame` /
//! `ResetDirection` / `PathTelemetry`) using `glyph-verify` (`Tape`, ShortLex shrinking,
//! `ReachTracker`, `SwarmMask`, exhaustive BFS + `Sut` conformance, and Tarjan SCC liveness).
//!
//! Zero stand-ins, zero sleeps, zero `unsafe`, deterministic and fast.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io::Cursor;
use std::time::{Duration, Instant};

use agent_dp_wire::{
    DataFrame, DataFrameError, PathTelemetry, ResetDirection, OP_STREAM_RESET,
    TELEMETRY_FLAG_STALLED_50MS,
};
use glyph_media::wire::{DEFAULT_MAX_INFLIGHT_STALLED_FRAMES, MAX_CTRL_MSG_BYTES};
use glyph_media::{
    encode_au, encode_gop_stream_new, parse_au, parse_gop_stream_new, read_ctrl_msg,
    write_ctrl_msg, AccessUnitHeader, CodecId, CustomFleetCodec, DecodedSurface, DeskMonitorSpec,
    DeskRtDatagram, EncodedUnit, GopStreamHeader, MediaColorInfo, MediaDecoder, MediaDecoderConfig,
    MediaEncoder, MediaEncoderConfig, MediaFrameInput, MediaGopReceiver, MediaGopSender,
    PairedControlMsg, PliRateLimiter, RawBgraCodec, UnitFlags, AU_HEADER_LEN,
    CUSTOM_FLEET_DEMO_CODEC_ID, ERR_STALE_GOP, GOP_STREAM_HEADER_LEN, MAX_AU_PAYLOAD_BYTES,
    MAX_CLIPBOARD_CTRL_BYTES, MEDIA_STREAM_KIND_GOP, MEDIA_WIRE_VERSION, PLI_MIN_INTERVAL,
};
use glyph_port::{ContentKind, Modifiers, MouseButton, SurfaceInput, SurfaceMeta};
use glyph_verify::{
    simulate, spec, swarm_fault_mask, ConformOptions, ExploreOptions, FailureId, FailureKind,
    Fairness, LivenessOptions, Model, Named, Property, ReachKind, ReachTracker, Refused, Sut, Tape,
    Temporal, TrialOptions,
};

// ── Shared deterministic frame, codec-spy, and boundary-value helpers ───────────────────────────

const TEST_W: u16 = 4;
const TEST_H: u16 = 4;

fn make_bgra_frame(width: u16, height: u16, bgra: [u8; 4], pts_us: u64) -> MediaFrameInput {
    MediaFrameInput::BgraCpu {
        width,
        height,
        stride: u32::from(width) * 4,
        pts_us,
        data: bgra.repeat(usize::from(width) * usize::from(height)),
    }
}

fn expected_bgra_bytes(width: u16, height: u16, bgra: [u8; 4]) -> Vec<u8> {
    bgra.repeat(usize::from(width) * usize::from(height))
}

fn surface_bgra_bytes(surface: &DecodedSurface) -> Option<&[u8]> {
    match surface {
        DecodedSurface::BgraCpu { data, .. } => Some(data.as_slice()),
        DecodedSurface::Nv12Cpu { .. } | DecodedSurface::GpuHandle { .. } => None,
    }
}

fn healthy_telemetry(srtt_us: u32) -> PathTelemetry {
    PathTelemetry {
        srtt_us,
        cwnd_bytes: 32_768,
        lost_packets: 0,
        max_datagram_payload: 1_200,
        tx_queue_age_ms: 4,
        flags: 0,
        pacing_rate_kbps: 8_000,
    }
}

fn stalled_telemetry(srtt_us: u32) -> PathTelemetry {
    PathTelemetry {
        srtt_us,
        cwnd_bytes: 16_384,
        lost_packets: 2,
        max_datagram_payload: 1_200,
        tx_queue_age_ms: 60,
        flags: TELEMETRY_FLAG_STALLED_50MS,
        pacing_rate_kbps: 4_000,
    }
}

fn default_custom_cfg(width: u16, height: u16, max_gop_frames: u32) -> MediaEncoderConfig {
    MediaEncoderConfig {
        codec_id: CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID),
        width,
        height,
        color_info: MediaColorInfo::Srgb,
        target_fps: 60,
        bitrate_kbps: 4_000,
        max_gop_frames,
    }
}

fn new_custom_encoder(width: u16, height: u16, max_gop_frames: u32) -> CustomFleetCodec {
    let mut enc = CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID);
    MediaEncoder::configure(&mut enc, default_custom_cfg(width, height, max_gop_frames))
        .expect("custom encoder configure");
    enc
}

/// Thin instrumentation wrapper around the real [`CustomFleetCodec`] decoder.
///
/// Forwards 100% of real decode/configure/flush operations to [`CustomFleetCodec`] while counting
/// `flushes` and `decodes_succeeded` and allowing deterministic one-shot configure/decode error
/// injection to test `MediaGopReceiver`'s error-recovery and `ResetDirection::Inbound` paths.
struct SpyDecoder {
    inner: CustomFleetCodec,
    flushes: u64,
    configures: u64,
    decodes_succeeded: u64,
    fail_next_configure: bool,
    fail_next_decode: bool,
}

impl SpyDecoder {
    fn new() -> Self {
        Self {
            inner: CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID),
            flushes: 0,
            configures: 0,
            decodes_succeeded: 0,
            fail_next_configure: false,
            fail_next_decode: false,
        }
    }
}

impl MediaDecoder for SpyDecoder {
    fn codec_id(&self) -> CodecId {
        MediaDecoder::codec_id(&self.inner)
    }

    fn configure(&mut self, cfg: MediaDecoderConfig) -> Result<(), String> {
        self.configures += 1;
        if self.fail_next_configure {
            self.fail_next_configure = false;
            return Err("injected configure fault".to_owned());
        }
        MediaDecoder::configure(&mut self.inner, cfg)
    }

    fn decode(&mut self, unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String> {
        if self.fail_next_decode {
            self.fail_next_decode = false;
            return Err("injected decode fault".to_owned());
        }
        let out = self.inner.decode(unit)?;
        if out.is_some() {
            self.decodes_succeeded += 1;
        }
        Ok(out)
    }

    fn flush_gop(&mut self) {
        self.flushes += 1;
        self.inner.flush_gop();
    }
}

/// Real [`MediaEncoder`] adapter over [`CustomFleetCodec`] that prepends a `CONFIG_ONLY` access
/// unit ahead of every `IDR` unit, exercising [`MediaGopSender`]'s multi-unit single-GOP framing
/// (`[StreamNew(CONFIG_ONLY), StreamAppend(IDR)]`) on the real wire path.
struct MultiUnitConfigIdrEncoder {
    inner: CustomFleetCodec,
}

impl MultiUnitConfigIdrEncoder {
    fn new() -> Self {
        Self {
            inner: CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID),
        }
    }
}

impl MediaEncoder for MultiUnitConfigIdrEncoder {
    fn codec_id(&self) -> CodecId {
        MediaEncoder::codec_id(&self.inner)
    }

    fn configure(&mut self, cfg: MediaEncoderConfig) -> Result<(), String> {
        MediaEncoder::configure(&mut self.inner, cfg)
    }

    fn reconfigure_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        self.inner.reconfigure_bitrate(bitrate_kbps)
    }

    fn request_idr(&mut self) {
        self.inner.request_idr();
    }

    fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
        let mut units = self.inner.encode(frame)?;
        if units.len() == 1 && units[0].flags.is_idr() {
            let cfg_unit = EncodedUnit {
                codec_id: units[0].codec_id,
                gop_id: 0,
                frame_seq: 0,
                pts_us: units[0].pts_us,
                flags: UnitFlags::CONFIG_ONLY,
                payload: vec![0x53, 0x50, 0x53, 0x01],
            };
            return Ok(vec![cfg_unit, units.remove(0)]);
        }
        Ok(units)
    }
}

fn pick_extreme_u32(tape: &mut Tape) -> u32 {
    const EDGES: [u32; 10] = [
        0,
        1,
        2,
        0x7fff_fffe,
        i32::MAX as u32,
        (i32::MAX as u32) + 1,
        u32::MAX - 4,
        u32::MAX - 2,
        u32::MAX - 1,
        u32::MAX,
    ];
    match tape.pick(12) {
        i if (i as usize) < EDGES.len() => EDGES[i as usize],
        10 => tape.uint_span(0, u64::from(u32::MAX)) as u32,
        _ => (tape.pick_u64() & u64::from(u32::MAX)) as u32,
    }
}

fn pick_extreme_u64(tape: &mut Tape) -> u64 {
    const EDGES: [u64; 9] = [
        0,
        1,
        u32::MAX as u64,
        (u32::MAX as u64) + 1,
        (i64::MAX as u64) - 1,
        i64::MAX as u64,
        (i64::MAX as u64) + 1,
        u64::MAX - 1,
        u64::MAX,
    ];
    match tape.pick(11) {
        i if (i as usize) < EDGES.len() => EDGES[i as usize],
        9 => tape.uint_span(0, u64::MAX),
        _ => tape.pick_u64(),
    }
}

fn pick_extreme_u16(tape: &mut Tape) -> u16 {
    const EDGES: [u16; 6] = [0, 1, 2, i16::MAX as u16, u16::MAX - 1, u16::MAX];
    match tape.pick(8) {
        i if (i as usize) < EDGES.len() => EDGES[i as usize],
        _ => tape.uint_span(0, u64::from(u16::MAX)) as u16,
    }
}

fn pick_nonzero_u16(tape: &mut Tape) -> u16 {
    const EDGES: [u16; 6] = [1, 2, 16, 1920, u16::MAX - 1, u16::MAX];
    match tape.pick(8) {
        i if (i as usize) < EDGES.len() => EDGES[i as usize],
        _ => tape.uint_span(1, u64::from(u16::MAX)) as u16,
    }
}

fn pick_codec_id(tape: &mut Tape) -> CodecId {
    match tape.pick(11) {
        0 => CodecId::Raw,
        1 => CodecId::Rle4,
        2 => CodecId::Deflate,
        3 => CodecId::H264AnnexB,
        4 => CodecId::HevcAnnexB,
        5 => CodecId::Av1Reserved,
        6 => CodecId::ZstdReserved,
        7 => CodecId::StandardReserved(7),
        8 => CodecId::StandardReserved(127),
        9 => CodecId::CustomFleet(128),
        _ => CodecId::CustomFleet(tape.uint_span(128, 255) as u8),
    }
}

fn pick_color_info(tape: &mut Tape) -> MediaColorInfo {
    match tape.pick(4) {
        0 => MediaColorInfo::Srgb,
        1 => MediaColorInfo::DisplayP3,
        2 => MediaColorInfo::Bt709Limited,
        _ => MediaColorInfo::Bt709Full,
    }
}

/// Independent non-wrapping `u64` reference helper for the sender's GOP progression
/// (`u32::MAX -> 1`, skipping the `0` "uninitialized" sentinel).
fn sender_next_gop(prev: u32) -> u32 {
    if prev == u32::MAX {
        1
    } else {
        prev + 1
    }
}

// ── Promise 1: GOP IDs and AU sequences survive u32::MAX -> 0 wraparound ────────────────────────

/// Promise 1: GOP IDs and access-unit sequence numbers survive wraparound across `u32::MAX -> 0`
/// (and `MediaGopSender`'s `u32::MAX -> 1`) without stalling or accepting stale frames.
///
/// Method: Deterministic `Tape` + `ReachTracker` PBT (`glyph_verify::simulate`) with ShortLex
/// shrinking starting near `u32::MAX - 4..=u32::MAX` (plus `i32::MAX` boundaries), verified
/// against an independent non-wrapping `u64` monotonic sequence oracle on BOTH:
/// (a) real `MediaGopSender` -> real `MediaGopReceiver` multi-frame GOP streams crossing
/// `u32::MAX -> 1`, and
/// (b) direct real `encode_gop_stream_new`/`encode_au` -> real `MediaGopReceiver` streams
/// stepping `gop_id` through `u32::MAX -> 0 -> 1` and `frame_seq` through `u32::MAX -> 0 -> 1`
/// (including wrap-boundary gap/duplicate rejection and antipodal `2^31` fail-closed rejection).
#[test]
fn gop_ids_and_au_sequences_survive_u32_wraparound_without_stalling_or_accepting_stale_frames() {
    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "sender_gop_matches_oracle");
    tmpl.expect(ReachKind::Always, "post_wrap_p_frame_stays_stream_append");
    tmpl.expect(ReachKind::Always, "post_wrap_stall_emits_outbound_reset");
    tmpl.expect(ReachKind::Always, "receiver_accepts_newer_wrapped_gop");
    tmpl.expect(ReachKind::Always, "stale_wrapped_gop_rejected_intact");
    tmpl.expect(ReachKind::Always, "direct_zero_gop_wrap_matches_u64_oracle");
    tmpl.expect(ReachKind::Always, "au_seq_wrap_across_zero_matches_oracle");
    tmpl.expect(ReachKind::Always, "au_seq_gap_at_wrap_rejected");
    tmpl.expect(ReachKind::Always, "antipodal_gop_rejected_closed");
    tmpl.expect(ReachKind::Always, "sender_frame_seq_wraps_cleanly");
    tmpl.expect(ReachKind::Sometimes, "sender_crossed_u32_max_to_one");
    tmpl.expect(
        ReachKind::Sometimes,
        "sender_frame_seq_crossed_u32_max_to_zero",
    );
    tmpl.expect(ReachKind::Sometimes, "stale_pre_wrap_rejected_after_wrap");
    tmpl.expect(
        ReachKind::Sometimes,
        "stale_u32_max_rejected_while_gop_zero",
    );
    tmpl.expect(ReachKind::Sometimes, "au_seq_crossed_u32_max_to_zero");

    let sim = simulate(
        &TrialOptions {
            name: "gop_and_au_wraparound".to_owned(),
            seed: 0x51a0_0001,
            trials: 96,
            shrink_replays: 400,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            let t0 = Instant::now();
            let mut now = t0;

            // ── Part A: Real MediaGopSender -> MediaGopReceiver crossing u32::MAX -> 1 ──────────
            let start_gop = match tape.pick(8) {
                0 => u32::MAX - 4,
                1 => u32::MAX - 3,
                2 => u32::MAX - 2,
                3 => u32::MAX - 1,
                4 => u32::MAX,
                5 => (i32::MAX as u32) - 2,
                6 => (i32::MAX as u32) - 1,
                _ => u32::MAX - (tape.uint_span(0, 6) as u32),
            };

            let start_frame_seq = u32::MAX - (tape.uint_span(1, 5) as u32);
            let mut sender = MediaGopSender::new(
                42,
                Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
                default_custom_cfg(TEST_W, TEST_H, 4),
            )
            .expect("sender");
            sender.set_gop_id(start_gop);
            sender.set_frame_seq(start_frame_seq);

            let mut receiver = MediaGopReceiver::new();
            let mut decoder = SpyDecoder::new();

            // Independent 64-bit monotonic oracle state (never uses wrapping_sub as i32).
            let mut expected_sender_gop = start_gop;
            let mut expected_sender_seq = start_frame_seq;
            let mut sender_seq_crossed_zero = false;
            let mut logical_gop_counter: u64 = 0;
            let mut oracle_last_good: Option<(u64, u32)> = None;
            let mut oracle_stales: u64 = 0;
            // Saved StreamNew frames with their true non-wrapping u64 ordinal.
            let mut history: Vec<(u64, u32, DataFrame)> = Vec::new();
            let mut pts: u64 = 1_000;
            let mut crossed_u32_max = false;
            let mut frames_in_cur_gop: u32 = 0;

            let gop_count = tape.uint_span(6, 11) as usize;
            for step in 0..gop_count {
                // Force a new GOP via one of four real sender mechanisms, including natural
                // `max_gop_frames` periodic IDR rollover (no PLI/stall/visibility trigger).
                if step > 0 {
                    match tape.pick(4) {
                        0 => {
                            sender
                                .handle_control(PairedControlMsg::Pli {
                                    last_good_gop: receiver.last_good_gop(),
                                    reason: "wrap_test_pli".to_owned(),
                                })
                                .expect("pli");
                        }
                        1 => {
                            let resets = sender.handle_telemetry(stalled_telemetry(10_000));
                            let expected_shed = vec![DataFrame::StreamReset {
                                direction: ResetDirection::Outbound,
                                error_code: ERR_STALE_GOP,
                            }];
                            rt.always(
                                "post_wrap_stall_emits_outbound_reset",
                                resets == expected_shed,
                            );
                            // Clear stall hysteresis so subsequent frames aren't inflight-capped.
                            let cleared = sender.handle_telemetry(healthy_telemetry(10_000));
                            rt.always("post_wrap_stall_emits_outbound_reset", cleared.is_empty());
                        }
                        2 => {
                            sender
                                .handle_control(PairedControlMsg::Visibility { visible: false })
                                .expect("hide");
                            sender
                                .handle_control(PairedControlMsg::Visibility { visible: true })
                                .expect("show");
                        }
                        _ => {
                            // Pad with P-frames up to max_gop_frames = 4 so the next frame triggers
                            // a natural periodic IDR rollover without PLI or stall.
                            while frames_in_cur_gop < 4 {
                                let pad_color = [step as u8, 0x70, frames_in_cur_gop as u8, 0xff];
                                pts += 16_667;
                                let pad = sender
                                    .submit_frame(&make_bgra_frame(TEST_W, TEST_H, pad_color, pts))
                                    .expect("pad p");
                                let prev_seq = expected_sender_seq;
                                expected_sender_seq = expected_sender_seq.wrapping_add(1);
                                if prev_seq == u32::MAX && expected_sender_seq == 0 {
                                    sender_seq_crossed_zero = true;
                                }
                                let pad_seq_ok = matches!(&pad[0], DataFrame::StreamAppend(b)
                                    if parse_au(
                                        b,
                                        CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID),
                                        expected_sender_gop,
                                    )
                                    .is_ok_and(|u| u.frame_seq == expected_sender_seq));
                                rt.always("sender_frame_seq_wraps_cleanly", pad_seq_ok);
                                rt.sometimes(
                                    "sender_frame_seq_crossed_u32_max_to_zero",
                                    sender_seq_crossed_zero,
                                );
                                let pad_ok = pad.len() == 1
                                    && matches!(pad[0], DataFrame::StreamAppend(_))
                                    && sender.current_gop_id() == expected_sender_gop;
                                rt.always("post_wrap_p_frame_stays_stream_append", pad_ok);
                                now += Duration::from_millis(16);
                                let pad_out =
                                    receiver.on_data_frame(pad[0].clone(), &mut decoder, now);
                                rt.always(
                                    "receiver_accepts_newer_wrapped_gop",
                                    pad_out.surface.is_some() && pad_out.reset_frame.is_none(),
                                );
                                frames_in_cur_gop += 1;
                            }
                        }
                    }
                }

                let prev_gop = expected_sender_gop;
                expected_sender_gop = sender_next_gop(expected_sender_gop);
                logical_gop_counter += 1;
                if prev_gop == u32::MAX && expected_sender_gop == 1 {
                    crossed_u32_max = true;
                }
                rt.sometimes("sender_crossed_u32_max_to_one", crossed_u32_max);

                let idr_color = [step as u8, 0x30, 0x90, 0xff];
                pts += 16_667;
                let idr_frames = sender
                    .submit_frame(&make_bgra_frame(TEST_W, TEST_H, idr_color, pts))
                    .expect("submit idr");
                frames_in_cur_gop = 1;
                let prev_idr_seq = expected_sender_seq;
                expected_sender_seq = expected_sender_seq.wrapping_add(1);
                if prev_idr_seq == u32::MAX && expected_sender_seq == 0 {
                    sender_seq_crossed_zero = true;
                }
                let idr_seq_ok = matches!(&idr_frames[0], DataFrame::StreamNew(b)
                    if parse_gop_stream_new(b).is_ok_and(|(_, u)| u.frame_seq == expected_sender_seq));
                rt.always("sender_frame_seq_wraps_cleanly", idr_seq_ok);
                rt.sometimes(
                    "sender_frame_seq_crossed_u32_max_to_zero",
                    sender_seq_crossed_zero,
                );
                let sender_ok = idr_frames.len() == 1
                    && matches!(idr_frames[0], DataFrame::StreamNew(_))
                    && sender.current_gop_id() == expected_sender_gop
                    && sender.current_gop_id() != 0;
                rt.always("sender_gop_matches_oracle", sender_ok);

                // Emit 1..=3 P-frames on the same GOP (staying within max_gop_frames = 4) and
                // confirm every one is StreamAppend (catches dropping `.max(1)` on wrap!).
                let p_count = tape.uint_span(1, 3) as usize;
                let mut p_frames = Vec::with_capacity(p_count);
                for p_idx in 0..p_count {
                    let p_color = [step as u8, 0x40u8.wrapping_add(p_idx as u8), 0xa0, 0xff];
                    pts += 16_667;
                    let frames = sender
                        .submit_frame(&make_bgra_frame(TEST_W, TEST_H, p_color, pts))
                        .expect("submit p");
                    frames_in_cur_gop += 1;
                    let prev_p_seq = expected_sender_seq;
                    expected_sender_seq = expected_sender_seq.wrapping_add(1);
                    if prev_p_seq == u32::MAX && expected_sender_seq == 0 {
                        sender_seq_crossed_zero = true;
                    }
                    let p_seq_ok = matches!(&frames[0], DataFrame::StreamAppend(b)
                        if parse_au(
                            b,
                            CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID),
                            expected_sender_gop,
                        )
                        .is_ok_and(|u| u.frame_seq == expected_sender_seq));
                    rt.always("sender_frame_seq_wraps_cleanly", p_seq_ok);
                    rt.sometimes(
                        "sender_frame_seq_crossed_u32_max_to_zero",
                        sender_seq_crossed_zero,
                    );
                    let is_append = frames.len() == 1
                        && matches!(frames[0], DataFrame::StreamAppend(_))
                        && sender.current_gop_id() == expected_sender_gop;
                    rt.always("post_wrap_p_frame_stays_stream_append", is_append);
                    p_frames.push((frames.into_iter().next().expect("p frame"), p_color));
                }

                let idr_wire = idr_frames.into_iter().next().expect("idr frame");
                history.push((logical_gop_counter, expected_sender_gop, idr_wire.clone()));

                // Deliver new GOP IDR to receiver.
                now += Duration::from_millis(16);
                let out = receiver.on_data_frame(idr_wire, &mut decoder, now);
                let want_idr_px = expected_bgra_bytes(TEST_W, TEST_H, idr_color);
                let strictly_newer =
                    oracle_last_good.is_none_or(|(prev_ord, _)| logical_gop_counter > prev_ord);
                oracle_last_good = Some((logical_gop_counter, expected_sender_gop));
                let accepted_ok = strictly_newer
                    && out.reset_frame.is_none()
                    && out.surface.as_ref().and_then(surface_bgra_bytes)
                        == Some(want_idr_px.as_slice())
                    && receiver.last_good_gop() == expected_sender_gop
                    && receiver
                        .active_gop()
                        .is_some_and(|h| h.gop_id == expected_sender_gop);
                rt.always("receiver_accepts_newer_wrapped_gop", accepted_ok);

                // Interleave a stale historical StreamNew BEFORE delivering P-frames on the active
                // GOP: stale arrival MUST be rejected AND MUST NOT disturb the active wrapped GOP.
                if history.len() >= 2 {
                    let pick_idx = tape.pick((history.len() - 1) as u64) as usize;
                    let (old_ord, old_gop, ref old_frame) = history[pick_idx];
                    let (cur_ord, cur_gop) = oracle_last_good.expect("active");
                    debug_assert!(old_ord < cur_ord);
                    now += Duration::from_millis(2);
                    let stale_out = receiver.on_data_frame(old_frame.clone(), &mut decoder, now);
                    oracle_stales += 1;
                    let stale_ok = stale_out.surface.is_none()
                        && stale_out.reset_frame
                            == Some(DataFrame::StreamReset {
                                direction: ResetDirection::Inbound,
                                error_code: ERR_STALE_GOP,
                            })
                        && receiver.stales_rejected() == oracle_stales
                        && receiver.last_good_gop() == cur_gop
                        && receiver.active_gop().is_some_and(|h| h.gop_id == cur_gop);
                    rt.always("stale_wrapped_gop_rejected_intact", stale_ok);
                    rt.sometimes(
                        "stale_pre_wrap_rejected_after_wrap",
                        crossed_u32_max && old_gop >= u32::MAX - 6 && cur_gop <= 8,
                    );
                }

                // Now deliver every P-frame on the active GOP and verify pixel-exact decoding
                // (proving the interleaved stale rejection left active_gop & decoder ref intact!).
                for (p_wire, p_color) in p_frames {
                    now += Duration::from_millis(16);
                    let p_out = receiver.on_data_frame(p_wire, &mut decoder, now);
                    let want_p_px = expected_bgra_bytes(TEST_W, TEST_H, p_color);
                    let p_ok = p_out.reset_frame.is_none()
                        && p_out.surface.as_ref().and_then(surface_bgra_bytes)
                            == Some(want_p_px.as_slice())
                        && receiver.last_good_gop() == expected_sender_gop;
                    rt.always("receiver_accepts_newer_wrapped_gop", p_ok);
                }
            }

            // Guarantee at least one post-wrap STALLED_50MS check if the trial didn't randomly pick it.
            let final_shed = sender.handle_telemetry(stalled_telemetry(12_000));
            rt.always(
                "post_wrap_stall_emits_outbound_reset",
                final_shed
                    == vec![DataFrame::StreamReset {
                        direction: ResetDirection::Outbound,
                        error_code: ERR_STALE_GOP,
                    }],
            );

            // ── Part B: Direct wire u32::MAX -> 0 -> 1 GOP wrap AND u32::MAX -> 0 AU seq wrap ───
            let mut rx_direct = MediaGopReceiver::new();
            let mut dec_direct = SpyDecoder::new();
            let base_gop_u64 = u64::from(u32::MAX) - tape.uint_span(1, 3);
            let direct_gops = tape.uint_span(5, 7);
            let mut direct_history: Vec<(u64, u32, DataFrame)> = Vec::new();
            let mut direct_oracle_latest: Option<(u64, u32)> = None;
            let mut direct_stales = 0u64;

            for delta in 0..direct_gops {
                let logical_gop = base_gop_u64 + delta;
                let wire_gop = logical_gop as u32;
                let mut enc = new_custom_encoder(TEST_W, TEST_H, 60);

                // Start frame_seq near u32::MAX so AU sequence wraps u32::MAX -> 0 -> 1 inside
                // this single GOP.
                let start_seq_u64 = u64::from(u32::MAX) - tape.uint_span(1, 2);
                let idr_color = [wire_gop as u8, 0x11, 0x22, 0xff];
                let mut idr_unit = enc
                    .encode(&make_bgra_frame(TEST_W, TEST_H, idr_color, 5_000 + delta))
                    .expect("enc idr")
                    .remove(0);
                idr_unit.gop_id = wire_gop;
                idr_unit.frame_seq = start_seq_u64 as u32;
                let hdr = GopStreamHeader {
                    version: MEDIA_WIRE_VERSION,
                    kind: MEDIA_STREAM_KIND_GOP,
                    session_id: 99,
                    gop_id: wire_gop,
                    codec_id: MediaEncoder::codec_id(&enc),
                    color_info: MediaColorInfo::Srgb,
                    width: TEST_W,
                    height: TEST_H,
                };
                let new_df = DataFrame::StreamNew(
                    encode_gop_stream_new(hdr, &idr_unit).expect("encode_gop_stream_new"),
                );
                direct_history.push((logical_gop, wire_gop, new_df.clone()));

                now += Duration::from_millis(16);
                let out = rx_direct.on_data_frame(new_df, &mut dec_direct, now);
                direct_oracle_latest = Some((logical_gop, wire_gop));
                let want_px = expected_bgra_bytes(TEST_W, TEST_H, idr_color);
                let zero_ok = out.reset_frame.is_none()
                    && out.surface.as_ref().and_then(surface_bgra_bytes)
                        == Some(want_px.as_slice())
                    && rx_direct.last_good_gop() == wire_gop
                    && rx_direct.active_gop().is_some_and(|h| h.gop_id == wire_gop);
                rt.always("direct_zero_gop_wrap_matches_u64_oracle", zero_ok);

                // When wire_gop == 0, explicitly replay stale u32::MAX to verify `has_good_gop`
                // (not `last_good_gop != 0`) rejects pre-wrap GOPs!
                if wire_gop == 0 {
                    for &(old_ord, old_gop, ref old_df) in &direct_history {
                        if old_ord < logical_gop {
                            now += Duration::from_millis(1);
                            let stale =
                                rx_direct.on_data_frame(old_df.clone(), &mut dec_direct, now);
                            direct_stales += 1;
                            let ok = stale.surface.is_none()
                                && stale.reset_frame
                                    == Some(DataFrame::StreamReset {
                                        direction: ResetDirection::Inbound,
                                        error_code: ERR_STALE_GOP,
                                    })
                                && rx_direct.stales_rejected() == direct_stales
                                && rx_direct.last_good_gop() == 0
                                && rx_direct.active_gop().is_some_and(|h| h.gop_id == 0);
                            rt.always("direct_zero_gop_wrap_matches_u64_oracle", ok);
                            rt.sometimes(
                                "stale_u32_max_rejected_while_gop_zero",
                                old_gop == u32::MAX && ok,
                            );
                        }
                    }
                }

                // Drive 4 consecutive P-frames whose frame_seq crosses u32::MAX -> 0 -> 1.
                let mut crossed_seq_zero = false;
                for seq_step in 1u64..=4 {
                    let prev_seq = (start_seq_u64 + seq_step - 1) as u32;
                    let cur_seq = (start_seq_u64 + seq_step) as u32;
                    if prev_seq == u32::MAX && cur_seq == 0 {
                        crossed_seq_zero = true;
                    }
                    let p_color = [wire_gop as u8, seq_step as u8, 0x77, 0xff];
                    let mut p_unit = enc
                        .encode(&make_bgra_frame(
                            TEST_W,
                            TEST_H,
                            p_color,
                            6_000 + delta * 10 + seq_step,
                        ))
                        .expect("enc p")
                        .remove(0);
                    p_unit.gop_id = wire_gop;
                    p_unit.frame_seq = cur_seq;
                    let app_df = DataFrame::StreamAppend(encode_au(&p_unit).expect("encode_au"));
                    now += Duration::from_millis(16);
                    let p_out = rx_direct.on_data_frame(app_df, &mut dec_direct, now);
                    let want_p = expected_bgra_bytes(TEST_W, TEST_H, p_color);
                    let seq_ok = p_out.reset_frame.is_none()
                        && p_out.surface.as_ref().and_then(surface_bgra_bytes)
                            == Some(want_p.as_slice())
                        && rx_direct.last_good_gop() == wire_gop;
                    rt.always("au_seq_wrap_across_zero_matches_oracle", seq_ok);
                }
                rt.sometimes("au_seq_crossed_u32_max_to_zero", crossed_seq_zero);

                // On the last GOP, inject a 1-step gap or duplicate across the wrap boundary
                // (`u32::MAX -> 1` or duplicate `0 -> 0`) and confirm immediate reset + flush!
                if delta + 1 == direct_gops {
                    let expected_next_seq = (start_seq_u64 + 5) as u32;
                    let bad_seq = match tape.pick(3) {
                        0 => expected_next_seq.wrapping_add(1), // 1-step forward gap
                        1 => expected_next_seq.wrapping_sub(1), // duplicate of previous seq
                        _ => expected_next_seq.wrapping_sub(2), // older seq
                    };
                    let mut bad_unit = enc
                        .encode(&make_bgra_frame(TEST_W, TEST_H, [9, 9, 9, 255], 9_999))
                        .expect("enc bad")
                        .remove(0);
                    bad_unit.gop_id = wire_gop;
                    bad_unit.frame_seq = bad_seq;
                    let flushes_before = dec_direct.flushes;
                    now += Duration::from_millis(300);
                    let gap_out = rx_direct.on_data_frame(
                        DataFrame::StreamAppend(encode_au(&bad_unit).expect("encode bad au")),
                        &mut dec_direct,
                        now,
                    );
                    let gap_ok = gap_out.surface.is_none()
                        && gap_out.reset_frame
                            == Some(DataFrame::StreamReset {
                                direction: ResetDirection::Inbound,
                                error_code: ERR_STALE_GOP,
                            })
                        && gap_out.pli_msg.is_some()
                        && rx_direct.active_gop().is_none()
                        && dec_direct.flushes == flushes_before + 1;
                    rt.always("au_seq_gap_at_wrap_rejected", gap_ok);
                }
            }

            // Antipodal distance (exact 2^31) must fail closed as stale rather than accepting
            // without advancing `last_good_gop`.
            let (_, latest_gop) = direct_oracle_latest.expect("latest gop");
            let antipode = latest_gop.wrapping_add(0x8000_0000);
            let mut enc_anti = new_custom_encoder(TEST_W, TEST_H, 60);
            let mut anti_unit = enc_anti
                .encode(&make_bgra_frame(TEST_W, TEST_H, [5, 5, 5, 255], 12_345))
                .expect("enc")
                .remove(0);
            anti_unit.gop_id = antipode;
            anti_unit.frame_seq = 1;
            let anti_hdr = GopStreamHeader {
                version: MEDIA_WIRE_VERSION,
                kind: MEDIA_STREAM_KIND_GOP,
                session_id: 99,
                gop_id: antipode,
                codec_id: MediaEncoder::codec_id(&enc_anti),
                color_info: MediaColorInfo::Srgb,
                width: TEST_W,
                height: TEST_H,
            };
            let anti_df = DataFrame::StreamNew(
                encode_gop_stream_new(anti_hdr, &anti_unit).expect("encode anti"),
            );
            let anti_out = rx_direct.on_data_frame(anti_df, &mut dec_direct, now);
            let anti_ok = anti_out.surface.is_none()
                && anti_out.reset_frame
                    == Some(DataFrame::StreamReset {
                        direction: ResetDirection::Inbound,
                        error_code: ERR_STALE_GOP,
                    })
                && rx_direct.last_good_gop() == latest_gop;
            rt.always("antipodal_gop_rejected_closed", anti_ok);
        },
    );

    sim.verdict.assert_ok();
    sim.reach.assert_all();
}

// ── Promise 2: Drops, reorders, duplicates, wrapped GOP switches always recover on keyframe ─────

#[derive(Clone)]
struct InFlightPacket {
    frame: DataFrame,
    session_id: u32,
    gop_id: u32,
    width: u16,
    height: u16,
    expected_bgra: Vec<u8>,
}

/// Promise 2: Real `MediaGopSender` and `MediaGopReceiver` survive out-of-order, dropped,
/// duplicate, stalled, paused, resized, faulted, multi-unit `[CONFIG_ONLY, IDR]`, and wrapped
/// GOP switches across `u32::MAX` and always recover pixel-exact decoding on the next keyframe.
///
/// Method: Deterministic `Tape` + `SwarmMask` (`swarm_fault_mask`) + `ReachTracker` network-fault
/// simulation (`glyph_verify::simulate`) with ShortLex shrinking driving real `MediaGopSender` ->
/// real `MediaGopReceiver` with real `CustomFleetCodec` (`SpyDecoder`) and a multi-unit
/// `[CONFIG_ONLY, IDR]` `MediaEncoder`, asserting pixel-exact decoded output, `flush_gop` on
/// every GOP switch, stall hysteresis/in-flight cap, visibility zero-encode pause, duplicate
/// orphan reset suppression, and mandatory recovery on the next keyframe.
#[test]
fn sender_and_receiver_recover_on_next_keyframe_after_drops_reorders_duplicates_and_wrapped_gop_switches(
) {
    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "decoded_pixels_exact");
    tmpl.expect(ReachKind::Always, "receiver_reset_always_inbound");
    tmpl.expect(ReachKind::Always, "sender_reset_always_outbound");
    tmpl.expect(ReachKind::Always, "gop_switch_flushes_decoder");
    tmpl.expect(ReachKind::Always, "visibility_hidden_emits_zero_frames");
    tmpl.expect(ReachKind::Always, "stall_hysteresis_and_inflight_cap_hold");
    tmpl.expect(
        ReachKind::Always,
        "duplicate_orphan_suppresses_second_reset",
    );
    tmpl.expect(ReachKind::Always, "keyframe_recovery_succeeds_pixel_exact");
    tmpl.expect(ReachKind::Always, "multi_unit_config_idr_shares_single_gop");
    tmpl.expect(ReachKind::Sometimes, "dropped_frame_fault_exercised");
    tmpl.expect(ReachKind::Sometimes, "reordered_frame_fault_exercised");
    tmpl.expect(ReachKind::Sometimes, "duplicated_frame_fault_exercised");
    tmpl.expect(ReachKind::Sometimes, "stall_shed_fault_exercised");
    tmpl.expect(ReachKind::Sometimes, "visibility_pause_exercised");
    tmpl.expect(ReachKind::Sometimes, "resize_reconfigure_exercised");
    tmpl.expect(
        ReachKind::Sometimes,
        "decoder_fault_and_session_restart_exercised",
    );
    tmpl.expect(ReachKind::Sometimes, "wrapped_across_u32_max_under_faults");

    let sim = simulate(
        &TrialOptions {
            name: "sender_receiver_fault_recovery".to_owned(),
            seed: 0x51a0_0002,
            trials: 96,
            shrink_replays: 400,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            let faults = swarm_fault_mask(tape, 7);
            let t0 = Instant::now();
            let mut now = t0;
            let mut session_id: u32 = 700;
            let start_gop = u32::MAX - (tape.uint_span(1, 4) as u32);
            let mut cur_w = TEST_W;
            let mut cur_h = TEST_H;

            let mut sender = MediaGopSender::new(
                session_id,
                Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
                default_custom_cfg(cur_w, cur_h, 4),
            )
            .expect("sender");
            sender.set_gop_id(start_gop);

            let mut receiver = MediaGopReceiver::new();
            let mut decoder = SpyDecoder::new();
            let mut inflight: VecDeque<InFlightPacket> = VecDeque::new();
            let mut pts: u64 = 10_000;
            let mut wrapped = false;
            let mut saw_u32_max = false;
            let mut orphan_reset_emitted_since_inactive = false;

            let steps = tape.uint_span(10, 22) as usize;
            for step in 0..steps {
                // 1. Optional fault/control event on sender or receiver.
                let event = tape.pick(8);
                match event {
                    // Visibility pause + resume + reveal.
                    1 if faults.enabled(4) => {
                        let encoded_before = sender.frames_encoded();
                        sender
                            .handle_control(PairedControlMsg::Visibility { visible: false })
                            .expect("hide");
                        let hidden_out = sender
                            .submit_frame(&make_bgra_frame(cur_w, cur_h, [1, 1, 1, 255], pts + 1))
                            .expect("hidden submit");
                        rt.always(
                            "visibility_hidden_emits_zero_frames",
                            hidden_out.is_empty()
                                && !sender.is_visible()
                                && sender.frames_encoded() == encoded_before,
                        );
                        sender
                            .handle_control(PairedControlMsg::Visibility { visible: true })
                            .expect("show");
                        now += Duration::from_millis(300);
                        if let Some(pli) = receiver.on_reveal(&mut decoder, now) {
                            sender.handle_control(pli).expect("reveal pli");
                        }
                        rt.sometimes("visibility_pause_exercised", true);
                    }
                    // STALLED_50MS telemetry shed + hysteresis + inflight cap check.
                    2 if faults.enabled(3) && sender.current_gop_id() > 0 => {
                        let gops_shed_before = sender.gops_shed();
                        let shed1 = sender.handle_telemetry(stalled_telemetry(25_000));
                        let shed2 = sender.handle_telemetry(stalled_telemetry(25_000));
                        rt.always(
                            "sender_reset_always_outbound",
                            shed1
                                == vec![DataFrame::StreamReset {
                                    direction: ResetDirection::Outbound,
                                    error_code: ERR_STALE_GOP,
                                }],
                        );
                        // Second stall tick in the same episode MUST NOT re-shed.
                        let hyst_ok =
                            shed2.is_empty() && sender.gops_shed() == gops_shed_before + 1;
                        // During stall episode, sender allows at most DEFAULT_MAX_INFLIGHT_STALLED_FRAMES
                        // submissions; the next submission must return empty with 0 frames encoded.
                        let mut cap_ok = hyst_ok;
                        for k in 0..=DEFAULT_MAX_INFLIGHT_STALLED_FRAMES {
                            pts += 16_000;
                            let bgra = [step as u8, k as u8, 0xee, 0xff];
                            let frames = sender
                                .submit_frame(&make_bgra_frame(cur_w, cur_h, bgra, pts))
                                .expect("stalled submit");
                            if k < DEFAULT_MAX_INFLIGHT_STALLED_FRAMES {
                                if frames.is_empty() {
                                    cap_ok = false;
                                }
                                let gop = sender.current_gop_id();
                                if gop == u32::MAX {
                                    saw_u32_max = true;
                                }
                                if saw_u32_max && gop < 16 {
                                    wrapped = true;
                                }
                                for f in frames {
                                    inflight.push_back(InFlightPacket {
                                        frame: f,
                                        session_id,
                                        gop_id: gop,
                                        width: cur_w,
                                        height: cur_h,
                                        expected_bgra: expected_bgra_bytes(cur_w, cur_h, bgra),
                                    });
                                }
                            } else if !frames.is_empty() {
                                cap_ok = false;
                            }
                        }
                        rt.always("stall_hysteresis_and_inflight_cap_hold", cap_ok);
                        // Clear stall episode.
                        let clear = sender.handle_telemetry(healthy_telemetry(15_000));
                        rt.always("stall_hysteresis_and_inflight_cap_hold", clear.is_empty());
                        rt.sometimes("stall_shed_fault_exercised", true);
                    }
                    // Resolution resize / bitrate reconfigure / target_hz == 0 pause.
                    3 if faults.enabled(5) => {
                        let (next_w, next_h) = if cur_w == TEST_W {
                            (6, 4)
                        } else {
                            (TEST_W, TEST_H)
                        };
                        // Brief target_hz == 0 pause emits 0 frames.
                        sender
                            .handle_control(PairedControlMsg::Configure {
                                serial: step as u64,
                                width: cur_w,
                                height: cur_h,
                                target_hz: 0,
                                max_kbps: 3_000,
                                scale_pct: 100,
                            })
                            .expect("pause hz=0");
                        let paused = sender
                            .submit_frame(&make_bgra_frame(cur_w, cur_h, [2, 2, 2, 255], pts + 1))
                            .expect("hz=0 submit");
                        rt.always("visibility_hidden_emits_zero_frames", paused.is_empty());

                        cur_w = next_w;
                        cur_h = next_h;
                        sender
                            .handle_control(PairedControlMsg::Configure {
                                serial: step as u64 + 1,
                                width: cur_w,
                                height: cur_h,
                                target_hz: 60,
                                max_kbps: 5_000,
                                scale_pct: 100,
                            })
                            .expect("resize configure");
                        rt.sometimes("resize_reconfigure_exercised", true);
                    }
                    // Transient decoder fault or session restart.
                    4 if faults.enabled(6) => {
                        match tape.pick(3) {
                            0 => decoder.fail_next_decode = true,
                            1 => {
                                // Trigger a reconfigure failure on next dimension change or fresh session.
                                decoder.fail_next_configure = true;
                                session_id = session_id.wrapping_add(1);
                                cur_w = if cur_w == TEST_W { 6 } else { TEST_W };
                                sender = MediaGopSender::new(
                                    session_id,
                                    Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
                                    default_custom_cfg(cur_w, cur_h, 4),
                                )
                                .expect("restarted sender");
                                sender.set_gop_id(u32::MAX - 1);
                                inflight.clear();
                            }
                            _ => {
                                // Inject a corrupted StreamNew or StreamAppend frame.
                                let bad = if tape.bool() {
                                    DataFrame::StreamNew(vec![0xff; 5])
                                } else {
                                    DataFrame::StreamAppend(vec![0xaa; 3])
                                };
                                now += Duration::from_millis(5);
                                let out = receiver.on_data_frame(bad, &mut decoder, now);
                                if let Some(rf) = out.reset_frame {
                                    rt.always(
                                        "receiver_reset_always_inbound",
                                        rf == DataFrame::StreamReset {
                                            direction: ResetDirection::Inbound,
                                            error_code: ERR_STALE_GOP,
                                        },
                                    );
                                }
                                orphan_reset_emitted_since_inactive = true;
                                if let Some(pli) = out.pli_msg {
                                    sender.handle_control(pli).expect("pli");
                                }
                            }
                        }
                        rt.sometimes("decoder_fault_and_session_restart_exercised", true);
                    }
                    _ => {}
                }

                // 2. Encode one frame on real MediaGopSender.
                pts += 16_667;
                let bgra = [
                    (step as u8).wrapping_mul(17),
                    (session_id & 0xff) as u8,
                    (cur_w & 0xff) as u8,
                    0xff,
                ];
                let frames = sender
                    .submit_frame(&make_bgra_frame(cur_w, cur_h, bgra, pts))
                    .expect("submit");
                let gop = sender.current_gop_id();
                if gop == u32::MAX {
                    saw_u32_max = true;
                }
                if saw_u32_max && gop < 16 {
                    wrapped = true;
                }
                rt.sometimes("wrapped_across_u32_max_under_faults", wrapped);

                for f in frames {
                    // Single-unit IDR keyframes (including natural max_gop_frames rollovers) must
                    // always open a new GOP via StreamNew, never ride inside StreamAppend.
                    if let DataFrame::StreamAppend(ref bytes) = f {
                        let au_hdr = AccessUnitHeader::from_bytes(bytes).expect("sender au hdr");
                        rt.always(
                            "keyframe_recovery_succeeds_pixel_exact",
                            !au_hdr.flags.is_idr(),
                        );
                    }
                    inflight.push_back(InFlightPacket {
                        frame: f,
                        session_id,
                        gop_id: gop,
                        width: cur_w,
                        height: cur_h,
                        expected_bgra: expected_bgra_bytes(cur_w, cur_h, bgra),
                    });
                }

                // 3. Deliver, drop, reorder, or duplicate from the in-flight queue.
                let deliver_budget = tape.uint_span(1, 3) as usize;
                for _ in 0..deliver_budget {
                    if inflight.is_empty() {
                        break;
                    }
                    let net_op = tape.pick(5);
                    if net_op == 1 && faults.enabled(0) {
                        // Drop front or chosen packet.
                        let idx = tape.pick(inflight.len() as u64) as usize;
                        inflight.remove(idx);
                        rt.sometimes("dropped_frame_fault_exercised", true);
                        continue;
                    }
                    let pkt = if net_op == 2 && faults.enabled(1) && inflight.len() >= 2 {
                        // Reorder: pick a non-front packet.
                        let idx = 1 + (tape.pick((inflight.len() - 1) as u64) as usize);
                        rt.sometimes("reordered_frame_fault_exercised", true);
                        inflight.remove(idx).expect("idx in range")
                    } else if net_op == 3 && faults.enabled(2) {
                        // Duplicate: clone front packet and keep original in queue.
                        rt.sometimes("duplicated_frame_fault_exercised", true);
                        inflight.front().cloned().expect("non-empty")
                    } else {
                        inflight.pop_front().expect("non-empty")
                    };

                    // Keep queue bounded so trials stay fast.
                    while inflight.len() > 16 {
                        inflight.pop_front();
                    }

                    let prev_active = receiver.active_gop();
                    let flushes_before = decoder.flushes;
                    let stales_before = receiver.stales_rejected();
                    let was_inactive = prev_active.is_none();
                    let is_append = matches!(pkt.frame, DataFrame::StreamAppend(_));
                    let is_new = matches!(pkt.frame, DataFrame::StreamNew(_));

                    now += Duration::from_millis(12);
                    let out = receiver.on_data_frame(pkt.frame.clone(), &mut decoder, now);

                    // Every receiver reset must strictly use ResetDirection::Inbound.
                    if let Some(ref rf) = out.reset_frame {
                        rt.always(
                            "receiver_reset_always_inbound",
                            *rf == DataFrame::StreamReset {
                                direction: ResetDirection::Inbound,
                                error_code: ERR_STALE_GOP,
                            },
                        );
                    }

                    // Duplicate orphan appends while inactive must not emit a second reset.
                    if was_inactive && is_append {
                        if orphan_reset_emitted_since_inactive {
                            rt.always(
                                "duplicate_orphan_suppresses_second_reset",
                                out.reset_frame.is_none(),
                            );
                        } else {
                            rt.always(
                                "duplicate_orphan_suppresses_second_reset",
                                out.reset_frame
                                    == Some(DataFrame::StreamReset {
                                        direction: ResetDirection::Inbound,
                                        error_code: ERR_STALE_GOP,
                                    }),
                            );
                            orphan_reset_emitted_since_inactive = true;
                        }
                    } else if receiver.active_gop().is_some() {
                        orphan_reset_emitted_since_inactive = false;
                    } else if !was_inactive && out.reset_frame.is_some() {
                        // Transitioned from active -> inactive via gap/malformed/decode-error reset.
                        orphan_reset_emitted_since_inactive = true;
                    } else if was_inactive
                        && is_new
                        && out.reset_frame.is_some()
                        && receiver.stales_rejected() == stales_before
                    {
                        // Malformed / configure-error / decode-error on StreamNew sets
                        // orphan_reset_sent = true (unlike stale StreamNew, which increments
                        // stales_rejected without arming orphan suppression).
                        orphan_reset_emitted_since_inactive = true;
                    }

                    // If we switched from one active GOP to a DIFFERENT accepted GOP, decoder
                    // MUST have been flushed.
                    if let (Some(old_hdr), Some(new_hdr)) = (prev_active, receiver.active_gop()) {
                        if old_hdr.gop_id != new_hdr.gop_id
                            || old_hdr.session_id != new_hdr.session_id
                        {
                            rt.always(
                                "gop_switch_flushes_decoder",
                                decoder.flushes > flushes_before,
                            );
                        }
                    }

                    // Whenever a surface is decoded, pixels and dimensions MUST match ground truth
                    // (proving delta P-frames never decoded against a stale reference).
                    if let Some(surface) = out.surface {
                        let (sw, sh) = surface.size_px();
                        let px_ok = sw == u32::from(pkt.width)
                            && sh == u32::from(pkt.height)
                            && surface_bgra_bytes(&surface) == Some(pkt.expected_bgra.as_slice())
                            && pkt.session_id
                                == receiver.active_gop().expect("active on surface").session_id
                            && pkt.gop_id
                                == receiver.active_gop().expect("active on surface").gop_id;
                        rt.always("decoded_pixels_exact", px_ok);
                    }

                    if let Some(pli) = out.pli_msg {
                        sender.handle_control(pli).expect("route pli");
                    }
                }
            }

            // ── 4. Mandatory Keyframe Recovery Liveness Check ───────────────────────────────────
            // Clear injected faults, restore visibility & healthy path, drain stale queue,
            // issue a fresh PLI, and verify immediate pixel-exact recovery on keyframe + 2 P-frames.
            decoder.fail_next_configure = false;
            decoder.fail_next_decode = false;
            inflight.clear();
            let _ = sender.handle_telemetry(healthy_telemetry(10_000));
            sender
                .handle_control(PairedControlMsg::Visibility { visible: true })
                .expect("recovery visible");
            now += PliRateLimiter::min_interval(receiver.srtt()) + Duration::from_millis(10);
            let recovery_pli =
                receiver
                    .on_reveal(&mut decoder, now)
                    .unwrap_or_else(|| PairedControlMsg::Pli {
                        last_good_gop: receiver.last_good_gop(),
                        reason: "explicit_recovery".to_owned(),
                    });
            sender.handle_control(recovery_pli).expect("recovery pli");

            let rec_idr_color = [0xde, 0xad, 0xbe, 0xff];
            pts += 16_667;
            let rec_idr = sender
                .submit_frame(&make_bgra_frame(cur_w, cur_h, rec_idr_color, pts))
                .expect("recovery idr");
            let rec_gop = sender.current_gop_id();
            now += Duration::from_millis(16);
            let idr_out = receiver.on_data_frame(rec_idr[0].clone(), &mut decoder, now);
            let want_idr = expected_bgra_bytes(cur_w, cur_h, rec_idr_color);
            let mut recovered = matches!(rec_idr[0], DataFrame::StreamNew(_))
                && idr_out.reset_frame.is_none()
                && idr_out.surface.as_ref().and_then(surface_bgra_bytes)
                    == Some(want_idr.as_slice())
                && receiver.active_gop().is_some_and(|h| h.gop_id == rec_gop)
                && receiver.last_good_gop() == rec_gop;

            for p in 1u8..=2 {
                let p_color = [0xca, 0xfe, p, 0xff];
                pts += 16_667;
                let p_frames = sender
                    .submit_frame(&make_bgra_frame(cur_w, cur_h, p_color, pts))
                    .expect("recovery p");
                now += Duration::from_millis(16);
                let p_out = receiver.on_data_frame(p_frames[0].clone(), &mut decoder, now);
                let want_p = expected_bgra_bytes(cur_w, cur_h, p_color);
                recovered &= matches!(p_frames[0], DataFrame::StreamAppend(_))
                    && p_out.reset_frame.is_none()
                    && p_out.surface.as_ref().and_then(surface_bgra_bytes)
                        == Some(want_p.as_slice())
                    && receiver.last_good_gop() == rec_gop;
            }
            rt.always("keyframe_recovery_succeeds_pixel_exact", recovered);

            // ── 5. Multi-unit [CONFIG_ONLY, IDR] single-GOP + dropped CONFIG_ONLY recovery ──────
            let mut mu_sender = MediaGopSender::new(
                888,
                Box::new(MultiUnitConfigIdrEncoder::new()),
                default_custom_cfg(TEST_W, TEST_H, 60),
            )
            .expect("multi-unit sender");
            mu_sender.set_gop_id(u32::MAX);
            let mut mu_rx = MediaGopReceiver::new();
            let mut mu_dec = SpyDecoder::new();

            let mu_color = [0x12, 0x34, 0x56, 0xff];
            let mu_frames = mu_sender
                .submit_frame(&make_bgra_frame(TEST_W, TEST_H, mu_color, 1_000))
                .expect("multi-unit idr");
            // Must emit [StreamNew(CONFIG_ONLY), StreamAppend(IDR)] on ONE wrapped GOP id = 1.
            let shape_ok = mu_frames.len() == 2
                && matches!(mu_frames[0], DataFrame::StreamNew(_))
                && matches!(mu_frames[1], DataFrame::StreamAppend(_))
                && mu_sender.current_gop_id() == 1;
            let cfg_out = mu_rx.on_data_frame(mu_frames[0].clone(), &mut mu_dec, now);
            let cfg_ok = cfg_out.surface.is_none()
                && cfg_out.reset_frame.is_none()
                && mu_rx.active_gop().is_some_and(|h| h.gop_id == 1)
                && mu_rx.last_good_gop() == 0;
            let idr_app_out = mu_rx.on_data_frame(mu_frames[1].clone(), &mut mu_dec, now);
            let want_mu = expected_bgra_bytes(TEST_W, TEST_H, mu_color);
            let idr_ok = idr_app_out.reset_frame.is_none()
                && idr_app_out.surface.as_ref().and_then(surface_bgra_bytes)
                    == Some(want_mu.as_slice())
                && mu_rx.last_good_gop() == 1;

            // Now drop CONFIG_ONLY on GOP 2 after an inbound reset and verify orphan IDR append
            // triggers StreamReset(Inbound) + PLI, then GOP 3 recovers cleanly!
            let _ = mu_rx.on_data_frame(
                DataFrame::StreamReset {
                    direction: ResetDirection::Inbound,
                    error_code: ERR_STALE_GOP,
                },
                &mut mu_dec,
                now,
            );
            mu_sender
                .handle_control(PairedControlMsg::Pli {
                    last_good_gop: 1,
                    reason: "gop2".to_owned(),
                })
                .expect("pli");
            let mu_g2 = mu_sender
                .submit_frame(&make_bgra_frame(
                    TEST_W,
                    TEST_H,
                    [0x22, 0x33, 0x44, 0xff],
                    2_000,
                ))
                .expect("g2");
            let orphan_out = mu_rx.on_data_frame(mu_g2[1].clone(), &mut mu_dec, now);
            let orphan_ok = orphan_out.surface.is_none()
                && orphan_out.reset_frame
                    == Some(DataFrame::StreamReset {
                        direction: ResetDirection::Inbound,
                        error_code: ERR_STALE_GOP,
                    })
                && orphan_out.pli_msg.is_some();
            // Second dropped append does not emit a duplicate reset.
            let orphan_dup = mu_rx.on_data_frame(mu_g2[1].clone(), &mut mu_dec, now);
            let dup_suppressed = orphan_dup.reset_frame.is_none();

            mu_sender
                .handle_control(orphan_out.pli_msg.expect("pli"))
                .expect("pli g3");
            let mu_g3_color = [0x99, 0x88, 0x77, 0xff];
            let mu_g3 = mu_sender
                .submit_frame(&make_bgra_frame(TEST_W, TEST_H, mu_g3_color, 3_000))
                .expect("g3");
            let _ = mu_rx.on_data_frame(mu_g3[0].clone(), &mut mu_dec, now);
            let rec_g3 = mu_rx.on_data_frame(mu_g3[1].clone(), &mut mu_dec, now);
            let want_g3 = expected_bgra_bytes(TEST_W, TEST_H, mu_g3_color);
            let g3_ok = rec_g3.reset_frame.is_none()
                && rec_g3.surface.as_ref().and_then(surface_bgra_bytes) == Some(want_g3.as_slice())
                && mu_rx.last_good_gop() == 3;

            rt.always(
                "multi_unit_config_idr_shares_single_gop",
                shape_ok && cfg_ok && idr_ok && orphan_ok && dup_suppressed && g3_ok,
            );
        },
    );

    sim.verdict.assert_ok();
    sim.reach.assert_all();
}

// ── Promise 3: OP_STREAM_RESET honors direction and never corrupts active newer GOP ─────────────

/// Four-GOP wraparound window `[u32::MAX - 1, u32::MAX, 0, 1]` used for exhaustive BFS +
/// Tarjan SCC liveness + real `MediaGopReceiver` `Sut` conformance.
const WRAP_WINDOW_GOPS: [u32; 4] = [u32::MAX - 1, u32::MAX, 0, 1];

fn gop_to_window_idx(gop_id: u32) -> u8 {
    WRAP_WINDOW_GOPS
        .iter()
        .position(|&g| g == gop_id)
        .expect("gop_id in WRAP_WINDOW_GOPS") as u8
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RxWrapView {
    last_good: Option<u8>,
    active: Option<u8>,
    last_decoded: bool,
    last_reset: Option<ResetDirection>,
    last_flushed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RxWrapAct {
    StreamNew(u8),
    StreamAppendValid,
    StreamAppendGap,
    Reset(ResetDirection),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RxWrapPred {
    NoActive,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RxWrapLaw {
    DeliverLatestWrappedKeyframe,
}

/// Independent reference model using plain non-wrapping `u8` ordinals (`0 < 1 < 2 < 3`) for the
/// `{u32::MAX - 1, u32::MAX, 0, 1}` wraparound boundary and all three `ResetDirection` values.
struct WrapResetSpec;

impl Model<RxWrapView, RxWrapAct> for WrapResetSpec {
    fn init(&self, out: &mut Vec<RxWrapView>) {
        out.push(RxWrapView {
            last_good: None,
            active: None,
            last_decoded: false,
            last_reset: None,
            last_flushed: false,
        });
    }

    fn actions(&self, state: &RxWrapView, out: &mut Vec<RxWrapAct>) {
        for idx in 0..4u8 {
            out.push(RxWrapAct::StreamNew(idx));
        }
        if state.active.is_some() {
            out.push(RxWrapAct::StreamAppendValid);
            out.push(RxWrapAct::StreamAppendGap);
        }
        out.push(RxWrapAct::Reset(ResetDirection::Outbound));
        out.push(RxWrapAct::Reset(ResetDirection::Inbound));
        out.push(RxWrapAct::Reset(ResetDirection::Both));
    }

    fn step(&self, state: &RxWrapView, action: &RxWrapAct) -> Option<RxWrapView> {
        let mut next = *state;
        match *action {
            RxWrapAct::StreamNew(idx) => {
                if let Some(lg) = state.last_good {
                    if idx < lg {
                        // Stale GOP: reject with Inbound reset; active & last_good untouched!
                        next.last_decoded = false;
                        next.last_reset = Some(ResetDirection::Inbound);
                        next.last_flushed = false;
                        return Some(next);
                    }
                }
                let switched = state.active.is_some_and(|cur| cur != idx);
                next.active = Some(idx);
                next.last_good = Some(state.last_good.map_or(idx, |lg| lg.max(idx)));
                next.last_decoded = true;
                next.last_reset = None;
                next.last_flushed = switched;
                Some(next)
            }
            RxWrapAct::StreamAppendValid => {
                state.active?;
                next.last_decoded = true;
                next.last_reset = None;
                next.last_flushed = false;
                Some(next)
            }
            RxWrapAct::StreamAppendGap => {
                state.active?;
                next.active = None;
                next.last_decoded = false;
                next.last_reset = Some(ResetDirection::Inbound);
                next.last_flushed = true;
                Some(next)
            }
            RxWrapAct::Reset(ResetDirection::Outbound) => {
                // Outbound STOP_SENDING never flushes inbound active GOP.
                next.last_decoded = false;
                next.last_reset = None;
                next.last_flushed = false;
                Some(next)
            }
            RxWrapAct::Reset(ResetDirection::Inbound | ResetDirection::Both) => {
                let had_active = state.active.is_some();
                next.active = None;
                next.last_decoded = false;
                next.last_reset = None;
                next.last_flushed = had_active;
                Some(next)
            }
        }
    }

    fn check(&self, state: &RxWrapView, out: &mut Vec<FailureId>) {
        // Active GOP can never be strictly older than last_good_gop.
        if let (Some(lg), Some(act)) = (state.last_good, state.active) {
            if act < lg {
                out.push(FailureId::new(
                    "active_gop_older_than_last_good",
                    FailureKind::Custom("active_stale".to_owned()),
                ));
            }
        }
        // Any emitted receiver reset must strictly be ResetDirection::Inbound.
        if let Some(dir) = state.last_reset {
            if dir != ResetDirection::Inbound {
                out.push(FailureId::new(
                    "receiver_emitted_non_inbound_reset",
                    FailureKind::Custom("bad_reset_dir".to_owned()),
                ));
            }
        }
    }
}

impl Named<RxWrapAct> for WrapResetSpec {
    fn action_name(&self, action: &RxWrapAct) -> String {
        match action {
            RxWrapAct::StreamNew(i) => format!("stream_new_{i}"),
            RxWrapAct::StreamAppendValid => "stream_append_valid".to_owned(),
            RxWrapAct::StreamAppendGap => "stream_append_gap".to_owned(),
            RxWrapAct::Reset(ResetDirection::Outbound) => "reset_outbound".to_owned(),
            RxWrapAct::Reset(ResetDirection::Inbound) => "reset_inbound".to_owned(),
            RxWrapAct::Reset(ResetDirection::Both) => "reset_both".to_owned(),
        }
    }
}

impl Temporal<RxWrapView, RxWrapAct, RxWrapPred, RxWrapLaw> for WrapResetSpec {
    fn holds(&self, p: &RxWrapPred, state: &RxWrapView) -> bool {
        match p {
            RxWrapPred::NoActive => state.active.is_none(),
            RxWrapPred::Active => state.active.is_some(),
        }
    }

    fn law(&self, action: &RxWrapAct) -> Option<RxWrapLaw> {
        // GOP index 3 (wire gop_id = 1, post-wrap) is always >= last_good in every state.
        match action {
            RxWrapAct::StreamNew(3) => Some(RxWrapLaw::DeliverLatestWrappedKeyframe),
            _ => None,
        }
    }

    fn properties(
        &self,
        props: &mut Vec<Property<RxWrapPred>>,
        fair: &mut Vec<Fairness<RxWrapLaw>>,
    ) {
        props.push(Property::LeadsTo {
            trigger: RxWrapPred::NoActive,
            response: RxWrapPred::Active,
        });
        props.push(Property::AlwaysEventually {
            pred: RxWrapPred::Active,
        });
        fair.push(Fairness::Weak {
            law: RxWrapLaw::DeliverLatestWrappedKeyframe,
        });
    }
}

/// Real `MediaGopReceiver` + `CustomFleetCodec` (`SpyDecoder`) SUT driven directly by
/// `Spec::conform`. Every field in `observe()` comes strictly from real receiver outputs and
/// real decoder callbacks (zero mirrored internal state).
struct RealReceiverWrapSut {
    rx: MediaGopReceiver,
    decoder: SpyDecoder,
    /// Producer-side encoder paired with the active GOP so `StreamAppendValid` produces genuine
    /// XOR-delta P-frames (which fail decode if `flush_gop()` was spuriously called!).
    producer_enc: CustomFleetCodec,
    producer_seq: u32,
    now: Instant,
    last_decoded: bool,
    last_reset: Option<ResetDirection>,
    last_flushed: bool,
}

impl RealReceiverWrapSut {
    fn new() -> Self {
        let producer_enc = new_custom_encoder(TEST_W, TEST_H, 60);
        Self {
            rx: MediaGopReceiver::new(),
            decoder: SpyDecoder::new(),
            producer_enc,
            producer_seq: u32::MAX,
            now: Instant::now(),
            last_decoded: false,
            last_reset: None,
            last_flushed: false,
        }
    }
}

impl Sut<RxWrapView, RxWrapAct> for RealReceiverWrapSut {
    fn reset(&mut self) {
        *self = Self::new();
    }

    fn apply(&mut self, action: &RxWrapAct) -> Result<(), Refused> {
        let flushes_before = self.decoder.flushes;
        self.now += Duration::from_millis(16);
        let outcome = match *action {
            RxWrapAct::StreamNew(idx) => {
                let wire_gop = WRAP_WINDOW_GOPS[usize::from(idx)];
                let mut enc = new_custom_encoder(TEST_W, TEST_H, 60);
                let mut unit = enc
                    .encode(&make_bgra_frame(
                        TEST_W,
                        TEST_H,
                        [idx, 0x20, 0x30, 0xff],
                        100,
                    ))
                    .expect("enc idr")
                    .remove(0);
                unit.gop_id = wire_gop;
                // Start every GOP at frame_seq = u32::MAX so the very first P-frame wraps -> 0!
                unit.frame_seq = u32::MAX;
                let hdr = GopStreamHeader {
                    version: MEDIA_WIRE_VERSION,
                    kind: MEDIA_STREAM_KIND_GOP,
                    session_id: 55,
                    gop_id: wire_gop,
                    codec_id: MediaEncoder::codec_id(&enc),
                    color_info: MediaColorInfo::Srgb,
                    width: TEST_W,
                    height: TEST_H,
                };
                let frame = DataFrame::StreamNew(
                    encode_gop_stream_new(hdr, &unit).expect("encode stream_new"),
                );
                let out = self.rx.on_data_frame(frame, &mut self.decoder, self.now);
                if out.surface.is_some() {
                    self.producer_enc = enc;
                    self.producer_seq = u32::MAX;
                }
                out
            }
            RxWrapAct::StreamAppendValid => {
                let Some(active) = self.rx.active_gop() else {
                    return Err(Refused);
                };
                self.producer_seq = self.producer_seq.wrapping_add(1);
                let mut unit = self
                    .producer_enc
                    .encode(&make_bgra_frame(
                        TEST_W,
                        TEST_H,
                        [self.producer_seq as u8, 0x40, 0x50, 0xff],
                        200,
                    ))
                    .expect("enc p")
                    .remove(0);
                unit.gop_id = active.gop_id;
                unit.frame_seq = self.producer_seq;
                let frame = DataFrame::StreamAppend(encode_au(&unit).expect("encode au"));
                self.rx.on_data_frame(frame, &mut self.decoder, self.now)
            }
            RxWrapAct::StreamAppendGap => {
                let Some(active) = self.rx.active_gop() else {
                    return Err(Refused);
                };
                let mut enc = new_custom_encoder(TEST_W, TEST_H, 60);
                let mut unit = enc
                    .encode(&make_bgra_frame(
                        TEST_W,
                        TEST_H,
                        [0x77, 0x88, 0x99, 0xff],
                        300,
                    ))
                    .expect("enc")
                    .remove(0);
                unit.gop_id = active.gop_id;
                unit.frame_seq = self.producer_seq.wrapping_add(2);
                let frame = DataFrame::StreamAppend(encode_au(&unit).expect("encode au"));
                self.rx.on_data_frame(frame, &mut self.decoder, self.now)
            }
            RxWrapAct::Reset(dir) => self.rx.on_data_frame(
                DataFrame::StreamReset {
                    direction: dir,
                    error_code: ERR_STALE_GOP,
                },
                &mut self.decoder,
                self.now,
            ),
        };
        self.last_decoded = outcome.surface.is_some();
        self.last_reset = outcome.reset_frame.map(|rf| match rf {
            DataFrame::StreamReset { direction, .. } => direction,
            other => panic!("unexpected non-reset control frame: {other:?}"),
        });
        self.last_flushed = self.decoder.flushes > flushes_before;
        Ok(())
    }

    fn observe(&self) -> RxWrapView {
        let last_good = if self.decoder.decodes_succeeded > 0 {
            Some(gop_to_window_idx(self.rx.last_good_gop()))
        } else {
            None
        };
        let active = self.rx.active_gop().map(|h| gop_to_window_idx(h.gop_id));
        RxWrapView {
            last_good,
            active,
            last_decoded: self.last_decoded,
            last_reset: self.last_reset,
            last_flushed: self.last_flushed,
        }
    }
}

/// Promise 3: `OP_STREAM_RESET` frames honor stream direction (`Outbound`, `Inbound`, `Both`),
/// reject invalid raw direction selectors, and never corrupt active receiver state or drop the
/// newer GOP across `u32::MAX -> 0 -> 1` boundaries.
///
/// Method:
/// 1. Exhaustive wire check on `DataFrame::StreamReset` (`OP_STREAM_RESET`) encoding/decoding
///    across all valid directions (`0`/`1`/`2`), invalid raw directions (`3..=u32::MAX`, the
///    historical `I13` raw-`gop_id` bug), and bad payload lengths.
/// 2. Exhaustive BFS safety + Tarjan SCC weak-fairness liveness + exact `Sut` conformance
///    (`glyph_verify::spec`) directly driving real `MediaGopReceiver` + `CustomFleetCodec` across
///    `{u32::MAX - 1, u32::MAX, 0, 1}` and all three `ResetDirection` variants (`Proof::Proved`).
/// 3. Deterministic `Tape` + `ReachTracker` PBT (`glyph_verify::simulate`) exercising sender
///    proactive sheds (`ResetDirection::Outbound`), receiver error/reject paths (`Inbound`),
///    cross-session restarts, and resets delivered right across a `u32::MAX -> 0 -> 1` boundary.
#[test]
fn stream_reset_frames_honor_direction_and_never_corrupt_active_state_or_drop_newer_gop() {
    // ── Part 1: Wire OP_STREAM_RESET direction codec contract ───────────────────────────────────
    for (dir, raw_dir) in [
        (ResetDirection::Both, 0u32),
        (ResetDirection::Inbound, 1u32),
        (ResetDirection::Outbound, 2u32),
    ] {
        for err_code in [0u32, ERR_STALE_GOP, i32::MAX as u32, u32::MAX] {
            let frame = DataFrame::StreamReset {
                direction: dir,
                error_code: err_code,
            };
            let wire = frame.encode_wire().expect("encode StreamReset");
            assert_eq!(wire.len(), 5 + 8);
            assert_eq!(wire[0], OP_STREAM_RESET);
            assert_eq!(u32::from_le_bytes(wire[1..5].try_into().unwrap()), 8);
            assert_eq!(u32::from_le_bytes(wire[5..9].try_into().unwrap()), raw_dir);
            assert_eq!(
                u32::from_le_bytes(wire[9..13].try_into().unwrap()),
                err_code
            );
            let decoded =
                DataFrame::decode_payload(OP_STREAM_RESET, &wire[5..]).expect("decode reset");
            assert_eq!(decoded, frame);
        }
    }
    // Raw GOP IDs (3, 14, u32::MAX, etc.) placed in the direction slot MUST be rejected!
    for invalid_dir in [3u32, 4, 14, 15, i32::MAX as u32, u32::MAX - 1, u32::MAX] {
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&invalid_dir.to_le_bytes());
        payload[4..8].copy_from_slice(&ERR_STALE_GOP.to_le_bytes());
        assert_eq!(
            DataFrame::decode_payload(OP_STREAM_RESET, &payload),
            Err(DataFrameError::InvalidResetDirection(invalid_dir))
        );
    }
    for bad_len in [0usize, 1, 4, 7, 9, 12, 16] {
        assert_eq!(
            DataFrame::decode_payload(OP_STREAM_RESET, &vec![0u8; bad_len]),
            Err(DataFrameError::BadResetLen(bad_len))
        );
    }

    // ── Part 2: Exhaustive BFS safety + Tarjan SCC liveness + Real MediaGopReceiver conform ─────
    let model = spec(WrapResetSpec);
    let space = model.explore(&ExploreOptions {
        name: "wrap_reset_bfs".to_owned(),
        max_states: Some(4_096),
        max_depth: None,
        deadlock: true,
    });
    assert!(
        space.states_len() >= 10,
        "BFS over 4-GOP wrap window must explore a non-trivial state space"
    );
    model.liveness(
        &space,
        &LivenessOptions {
            name: "wrap_reset_liveness".to_owned(),
        },
    );
    let mut sut = RealReceiverWrapSut::new();
    model.conform(
        &space,
        &mut sut,
        &ConformOptions {
            name: "wrap_reset_real_sut_conform".to_owned(),
            ..ConformOptions::default()
        },
    );

    // ── Part 3: Tape PBT over sender->receiver vs receiver->sender resets & session restarts ───
    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "sender_shed_is_always_outbound");
    tmpl.expect(ReachKind::Always, "outbound_reset_preserves_active_gop");
    tmpl.expect(
        ReachKind::Always,
        "inbound_and_both_reset_flush_only_when_active",
    );
    tmpl.expect(ReachKind::Always, "reset_preserves_last_good_across_wrap");
    tmpl.expect(ReachKind::Always, "stale_stream_never_corrupts_newer_gop");
    tmpl.expect(ReachKind::Always, "all_error_paths_emit_inbound_reset");
    tmpl.expect(ReachKind::Always, "session_restart_resets_monotonicity");
    tmpl.expect(ReachKind::Sometimes, "outbound_reset_at_wrap_boundary");
    tmpl.expect(
        ReachKind::Sometimes,
        "inbound_reset_then_stale_rejected_at_wrap",
    );
    tmpl.expect(
        ReachKind::Sometimes,
        "both_reset_then_newer_accepted_at_wrap",
    );

    let sim = simulate(
        &TrialOptions {
            name: "stream_reset_direction_and_wrap".to_owned(),
            seed: 0x51a0_0003,
            trials: 96,
            shrink_replays: 400,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            let mut now = Instant::now();
            let mut session_id = 100u32;
            let mut sender = MediaGopSender::new(
                session_id,
                Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
                default_custom_cfg(TEST_W, TEST_H, 60),
            )
            .expect("sender");
            // Before any GOP is emitted (gop_id == 0), proactive shed emits no StreamReset.
            let pre_shed = sender.handle_telemetry(stalled_telemetry(10_000));
            rt.always("sender_shed_is_always_outbound", pre_shed.is_empty());
            let _ = sender.handle_telemetry(healthy_telemetry(10_000));

            let start = u32::MAX - (tape.uint_span(1, 3) as u32);
            sender.set_gop_id(start);

            let mut rx = MediaGopReceiver::new();
            let mut dec = SpyDecoder::new();
            let mut pts = 1_000u64;
            let mut older_stream_new: Option<(u32, DataFrame)> = None;

            for round in 0..7u32 {
                if round > 0 {
                    // Sender proactive shed MUST emit ResetDirection::Outbound at every GOP ID
                    // including u32::MAX - 1, u32::MAX, 1, 2.
                    let shed = sender.handle_telemetry(stalled_telemetry(15_000));
                    rt.always(
                        "sender_shed_is_always_outbound",
                        shed == vec![DataFrame::StreamReset {
                            direction: ResetDirection::Outbound,
                            error_code: ERR_STALE_GOP,
                        }],
                    );
                    let _ = sender.handle_telemetry(healthy_telemetry(15_000));
                }

                let idr_color = [round as u8, 0x10, 0x20, 0xff];
                pts += 16_000;
                let idr = sender
                    .submit_frame(&make_bgra_frame(TEST_W, TEST_H, idr_color, pts))
                    .expect("idr");
                let cur_gop = sender.current_gop_id();

                let p1_color = [round as u8, 0x30, 0x40, 0xff];
                pts += 16_000;
                let p1 = sender
                    .submit_frame(&make_bgra_frame(TEST_W, TEST_H, p1_color, pts))
                    .expect("p1");

                let p2_color = [round as u8, 0x50, 0x60, 0xff];
                pts += 16_000;
                let p2 = sender
                    .submit_frame(&make_bgra_frame(TEST_W, TEST_H, p2_color, pts))
                    .expect("p2");

                // Deliver newer GOP IDR.
                now += Duration::from_millis(16);
                let out_idr = rx.on_data_frame(idr[0].clone(), &mut dec, now);
                rt.always(
                    "stale_stream_never_corrupts_newer_gop",
                    out_idr.surface.is_some()
                        && out_idr.reset_frame.is_none()
                        && rx.active_gop().is_some_and(|h| h.gop_id == cur_gop)
                        && rx.last_good_gop() == cur_gop,
                );

                // Inject an Outbound reset (sender->receiver STOP_SENDING on the reverse lane)
                // with an arbitrary error_code right while `cur_gop` is active: MUST NOT flush
                // decoder, MUST NOT clear active_gop, MUST NOT break subsequent P-frame!
                let err_code = pick_extreme_u32(tape);
                let flushes_before = dec.flushes;
                now += Duration::from_millis(2);
                let out_rst = rx.on_data_frame(
                    DataFrame::StreamReset {
                        direction: ResetDirection::Outbound,
                        error_code: err_code,
                    },
                    &mut dec,
                    now,
                );
                let out_p1 = rx.on_data_frame(p1[0].clone(), &mut dec, now);
                let want_p1 = expected_bgra_bytes(TEST_W, TEST_H, p1_color);
                let outbound_ok = out_rst.surface.is_none()
                    && out_rst.reset_frame.is_none()
                    && out_rst.pli_msg.is_none()
                    && dec.flushes == flushes_before
                    && rx.active_gop().is_some_and(|h| h.gop_id == cur_gop)
                    && out_p1.reset_frame.is_none()
                    && out_p1.surface.as_ref().and_then(surface_bgra_bytes)
                        == Some(want_p1.as_slice());
                rt.always("outbound_reset_preserves_active_gop", outbound_ok);
                rt.sometimes(
                    "outbound_reset_at_wrap_boundary",
                    outbound_ok && (cur_gop == u32::MAX || cur_gop == 1),
                );

                // Inject stale older GOP while `cur_gop` is active: must emit Inbound reset and
                // leave `cur_gop` intact so `p2` still decodes pixel-exact!
                if let Some((_old_gop, ref old_df)) = older_stream_new {
                    let flushes_stale = dec.flushes;
                    let stale_out = rx.on_data_frame(old_df.clone(), &mut dec, now);
                    let p2_out = rx.on_data_frame(p2[0].clone(), &mut dec, now);
                    let want_p2 = expected_bgra_bytes(TEST_W, TEST_H, p2_color);
                    rt.always(
                        "stale_stream_never_corrupts_newer_gop",
                        stale_out.surface.is_none()
                            && stale_out.reset_frame
                                == Some(DataFrame::StreamReset {
                                    direction: ResetDirection::Inbound,
                                    error_code: ERR_STALE_GOP,
                                })
                            && dec.flushes == flushes_stale
                            && p2_out.reset_frame.is_none()
                            && p2_out.surface.as_ref().and_then(surface_bgra_bytes)
                                == Some(want_p2.as_slice()),
                    );
                }

                // Now exercise Inbound or Both reset right across the wrap boundary.
                let reset_dir = if tape.bool() {
                    ResetDirection::Inbound
                } else {
                    ResetDirection::Both
                };
                let flushes_pre_rst = dec.flushes;
                let rst_out = rx.on_data_frame(
                    DataFrame::StreamReset {
                        direction: reset_dir,
                        error_code: ERR_STALE_GOP,
                    },
                    &mut dec,
                    now,
                );
                // Second reset while already inactive must NOT spuriously flush decoder again!
                let second_rst = rx.on_data_frame(
                    DataFrame::StreamReset {
                        direction: reset_dir,
                        error_code: ERR_STALE_GOP,
                    },
                    &mut dec,
                    now,
                );
                let flush_ok = rst_out.surface.is_none()
                    && rst_out.reset_frame.is_none()
                    && rx.active_gop().is_none()
                    && dec.flushes == flushes_pre_rst + 1
                    && second_rst.reset_frame.is_none()
                    && dec.flushes == flushes_pre_rst + 1;
                rt.always("inbound_and_both_reset_flush_only_when_active", flush_ok);

                // Even after Inbound/Both reset, `last_good_gop` is preserved, so an older GOP
                // from before the reset/wrap is STILL rejected as stale!
                let preserved_ok = rx.last_good_gop() == cur_gop;
                rt.always("reset_preserves_last_good_across_wrap", preserved_ok);
                if let Some((old_gop, ref old_df)) = older_stream_new {
                    let post_rst_stale = rx.on_data_frame(old_df.clone(), &mut dec, now);
                    let still_rejected = post_rst_stale.surface.is_none()
                        && post_rst_stale.reset_frame
                            == Some(DataFrame::StreamReset {
                                direction: ResetDirection::Inbound,
                                error_code: ERR_STALE_GOP,
                            })
                        && rx.last_good_gop() == cur_gop;
                    rt.always("reset_preserves_last_good_across_wrap", still_rejected);
                    rt.sometimes(
                        "inbound_reset_then_stale_rejected_at_wrap",
                        reset_dir == ResetDirection::Inbound
                            && (cur_gop == 1 || old_gop == u32::MAX),
                    );
                    rt.sometimes(
                        "both_reset_then_newer_accepted_at_wrap",
                        reset_dir == ResetDirection::Both && (cur_gop == 1 || old_gop == u32::MAX),
                    );
                }

                older_stream_new = Some((cur_gop, idr[0].clone()));
            }

            // Verify every receiver error path (configure failure, decode failure on StreamNew,
            // decode failure on StreamAppend, malformed StreamNew, malformed StreamAppend) emits
            // strictly `ResetDirection::Inbound`.
            let expected_in = Some(DataFrame::StreamReset {
                direction: ResetDirection::Inbound,
                error_code: ERR_STALE_GOP,
            });
            let mut err_ok = true;
            // 1. Malformed StreamNew
            now += Duration::from_millis(300);
            err_ok &= rx
                .on_data_frame(DataFrame::StreamNew(vec![0u8; 3]), &mut dec, now)
                .reset_frame
                == expected_in;
            // 2. Decode failure on StreamNew
            sender
                .handle_control(PairedControlMsg::Pli {
                    last_good_gop: rx.last_good_gop(),
                    reason: "err_check".to_owned(),
                })
                .expect("pli");
            pts += 16_000;
            let good_idr = sender
                .submit_frame(&make_bgra_frame(TEST_W, TEST_H, [1, 2, 3, 255], pts))
                .expect("idr");
            pts += 16_000;
            let good_p = sender
                .submit_frame(&make_bgra_frame(TEST_W, TEST_H, [4, 5, 6, 255], pts))
                .expect("p");
            dec.fail_next_decode = true;
            now += Duration::from_millis(300);
            err_ok &= rx
                .on_data_frame(good_idr[0].clone(), &mut dec, now)
                .reset_frame
                == expected_in;
            // 3. Re-deliver good IDR cleanly, then fail decode on StreamAppend.
            now += Duration::from_millis(300);
            err_ok &= rx
                .on_data_frame(good_idr[0].clone(), &mut dec, now)
                .surface
                .is_some();
            dec.fail_next_decode = true;
            err_ok &= rx
                .on_data_frame(good_p[0].clone(), &mut dec, now)
                .reset_frame
                == expected_in;
            // 4. Re-deliver good IDR cleanly, then malformed StreamAppend.
            now += Duration::from_millis(300);
            err_ok &= rx
                .on_data_frame(good_idr[0].clone(), &mut dec, now)
                .surface
                .is_some();
            err_ok &= rx
                .on_data_frame(DataFrame::StreamAppend(vec![0u8; 4]), &mut dec, now)
                .reset_frame
                == expected_in;
            // 5. Configure failure on new resolution.
            let mut rx_cfg = MediaGopReceiver::new();
            let mut dec_cfg = SpyDecoder::new();
            dec_cfg.fail_next_configure = true;
            err_ok &= rx_cfg
                .on_data_frame(good_idr[0].clone(), &mut dec_cfg, now)
                .reset_frame
                == expected_in;
            rt.always("all_error_paths_emit_inbound_reset", err_ok);

            // Session restart (`session_id` change) resets GOP monotonicity so a fresh peer
            // starting at gop_id = 1 is NOT rejected as stale even if the old session was at 100.
            session_id = session_id.wrapping_add(1);
            let mut new_sender = MediaGopSender::new(
                session_id,
                Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
                default_custom_cfg(TEST_W, TEST_H, 60),
            )
            .expect("new session sender");
            let restart_color = [0xaa, 0xbb, 0xcc, 0xff];
            let restart_idr = new_sender
                .submit_frame(&make_bgra_frame(TEST_W, TEST_H, restart_color, 50_000))
                .expect("restart idr");
            let restart_out = rx.on_data_frame(restart_idr[0].clone(), &mut dec, now);
            let want_restart = expected_bgra_bytes(TEST_W, TEST_H, restart_color);
            rt.always(
                "session_restart_resets_monotonicity",
                restart_out.reset_frame.is_none()
                    && restart_out.surface.as_ref().and_then(surface_bgra_bytes)
                        == Some(want_restart.as_slice())
                    && rx.last_good_gop() == 1
                    && rx
                        .active_gop()
                        .is_some_and(|h| h.session_id == session_id && h.gop_id == 1),
            );
        },
    );

    sim.verdict.assert_ok();
    sim.reach.assert_all();
}

// ── Promise 4: Wire codecs round-trip across extremes and reject malformed bytes safely ─────────

fn pick_surface_input(tape: &mut Tape) -> SurfaceInput {
    let mods = Modifiers {
        shift: tape.bool(),
        ctrl: tape.bool(),
        alt: tape.bool(),
        super_key: tape.bool(),
    };
    match tape.pick(6) {
        0 => SurfaceInput::Key {
            key: tape.ascii(8),
            code: if tape.bool() {
                Some(tape.ascii(8))
            } else {
                None
            },
            text: if tape.bool() {
                Some(tape.ascii(8))
            } else {
                None
            },
            pressed: tape.bool(),
            repeat: tape.bool(),
            mods,
        },
        1 => SurfaceInput::PointerMotion {
            x: (tape.int_span(-10_000, 10_000) as f32) * 0.25,
            y: (tape.int_span(-10_000, 10_000) as f32) * 0.25,
            mods,
        },
        2 => SurfaceInput::PointerLeave,
        3 => SurfaceInput::PointerButton {
            button: match tape.pick(4) {
                0 => MouseButton::Left,
                1 => MouseButton::Right,
                2 => MouseButton::Middle,
                _ => MouseButton::Other(pick_extreme_u16(tape)),
            },
            pressed: tape.bool(),
            x: (tape.int_span(-4096, 4096) as f32) * 0.5,
            y: (tape.int_span(-4096, 4096) as f32) * 0.5,
            mods,
        },
        4 => SurfaceInput::Scroll {
            dx: (tape.int_span(-512, 512) as f32) * 0.25,
            dy: (tape.int_span(-512, 512) as f32) * 0.25,
            x: 10.0,
            y: 20.0,
            mods,
        },
        _ => SurfaceInput::Paste(tape.ascii(24)),
    }
}

fn pick_paired_ctrl_msg(tape: &mut Tape) -> PairedControlMsg {
    match tape.pick(14) {
        0 => PairedControlMsg::Hello {
            session_id: pick_extreme_u32(tape),
            meta: SurfaceMeta {
                title: tape.ascii(12),
                app_id: tape.ascii(8),
                kind: ContentKind::ExternalTexture,
                initial_depth: 0.0,
                takes_key_focus: tape.bool(),
                ..SurfaceMeta::default()
            },
            codec_id: pick_codec_id(tape).to_u8(),
            color_info: pick_color_info(tape).to_u8(),
            width: pick_nonzero_u16(tape),
            height: pick_nonzero_u16(tape),
        },
        1 => PairedControlMsg::Configure {
            serial: pick_extreme_u64(tape),
            width: pick_extreme_u16(tape),
            height: pick_extreme_u16(tape),
            target_hz: pick_extreme_u16(tape),
            max_kbps: pick_extreme_u32(tape),
            scale_pct: pick_extreme_u16(tape),
        },
        2 => PairedControlMsg::Visibility {
            visible: tape.bool(),
        },
        3 => PairedControlMsg::Input {
            event: pick_surface_input(tape),
        },
        4 => PairedControlMsg::Pli {
            last_good_gop: pick_extreme_u32(tape),
            reason: tape.ascii(16),
        },
        5 => PairedControlMsg::ReleaseKeys,
        6 => PairedControlMsg::DeskGeometry {
            width: pick_extreme_u16(tape),
            height: pick_extreme_u16(tape),
            scale_fp8: pick_extreme_u16(tape),
            virtual_output: tape.bool(),
        },
        7 => PairedControlMsg::CursorShape {
            hash: pick_extreme_u64(tape),
            width: pick_extreme_u16(tape),
            height: pick_extreme_u16(tape),
            hotspot_x: tape.int_span(i64::from(i16::MIN), i64::from(i16::MAX)) as i16,
            hotspot_y: tape.int_span(i64::from(i16::MIN), i64::from(i16::MAX)) as i16,
            rgba_b64: tape.ascii(20),
        },
        8 => PairedControlMsg::PointerMode {
            relative: tape.bool(),
        },
        9 => PairedControlMsg::Clipboard {
            seq: pick_extreme_u64(tape),
            mime: "text/plain".to_owned(),
            text: tape.ascii(32),
        },
        10 => PairedControlMsg::AudioConfig {
            enabled: tape.bool(),
            sample_rate: pick_extreme_u32(tape),
            channels: tape.uint_span(1, 8) as u8,
            frame_ms: tape.uint_span(1, 20) as u8,
            frame_samples: pick_extreme_u16(tape),
            mute_local: tape.bool(),
        },
        11 => {
            let count = tape.pick(3) as usize;
            let mut monitors = Vec::with_capacity(count);
            for i in 0..count {
                monitors.push(DeskMonitorSpec {
                    index: i as u16,
                    label: tape.ascii(8),
                    capability: format!("stage.desk.screen/v1/{i}"),
                    width: pick_nonzero_u16(tape),
                    height: pick_nonzero_u16(tape),
                    x: tape.int_span(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                    y: tape.int_span(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                });
            }
            PairedControlMsg::DeskMonitors { monitors }
        }
        12 => PairedControlMsg::PointerDelta {
            dx: pick_finite_f32(tape),
            dy: pick_finite_f32(tape),
        },
        _ => PairedControlMsg::Close {
            reason: tape.bool().then(|| tape.ascii(24)),
        },
    }
}

fn pick_finite_f32(tape: &mut Tape) -> f32 {
    const EDGES: [f32; 8] = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        f32::MIN_POSITIVE,
        -f32::MIN_POSITIVE,
        f32::MAX,
        f32::MIN,
    ];
    match tape.pick(10) {
        i if (i as usize) < EDGES.len() => EDGES[i as usize],
        _ => (tape.int_span(-1_000_000, 1_000_000) as f32) * 0.0625,
    }
}

/// Promise 4: Wire codecs (`GopStreamHeader`, `AccessUnitHeader`, `encode_gop_stream_new` /
/// `parse_gop_stream_new`, `encode_au` / `parse_au`, `DeskRtDatagram`, `PairedControlMsg`,
/// `write_ctrl_msg` / `read_ctrl_msg`) round-trip cleanly across extreme sequence boundaries
/// (`0`, `1`, `i32::MAX`, `u32::MAX`, `u64::MAX`) and reject truncated, oversized, or malformed
/// bytes without panicking.
///
/// Method: Deterministic `Tape` + `ReachTracker` PBT (`glyph_verify::simulate`) verifying exact
/// independent LE byte layouts, lossless round-trips over all enum variants and boundary integers,
/// cap enforcement (`MAX_AU_PAYLOAD_BYTES`, `MAX_DESK_RT_DATAGRAM_BYTES`,
/// `MAX_CLIPBOARD_CTRL_BYTES`, `MAX_CTRL_MSG_BYTES`), and panic-free rejection of truncations,
/// trailing garbage, invalid tags/versions/kinds, zero dimensions, non-finite floats, and
/// arbitrary adversarial byte slices.
#[test]
fn wire_codecs_round_trip_across_extreme_boundaries_and_reject_malformed_bytes_without_panicking() {
    // ── One-time cap boundary checks (kept outside PBT loop so runtime stays tiny) ──────────────
    let over_au_unit = EncodedUnit {
        codec_id: CodecId::Raw,
        gop_id: u32::MAX,
        frame_seq: u32::MAX,
        pts_us: u64::MAX,
        flags: UnitFlags::IDR,
        payload: vec![0u8; MAX_AU_PAYLOAD_BYTES + 1],
    };
    let valid_hdr = GopStreamHeader {
        version: MEDIA_WIRE_VERSION,
        kind: MEDIA_STREAM_KIND_GOP,
        session_id: u32::MAX,
        gop_id: u32::MAX,
        codec_id: CodecId::Raw,
        color_info: MediaColorInfo::Bt709Full,
        width: u16::MAX,
        height: u16::MAX,
    };
    assert!(encode_au(&over_au_unit).is_err());
    assert!(encode_gop_stream_new(valid_hdr, &over_au_unit).is_err());

    // Exact MAX_AU_PAYLOAD_BYTES header decodes cleanly in AccessUnitHeader::from_bytes, while
    // MAX_AU_PAYLOAD_BYTES + 1 and u32::MAX are rejected.
    let mut au_cap = AccessUnitHeader {
        au_len: MAX_AU_PAYLOAD_BYTES as u32,
        frame_seq: u32::MAX,
        pts_us: u64::MAX,
        flags: UnitFlags::IDR.union(UnitFlags::CONFIG_ONLY),
    }
    .to_bytes();
    assert_eq!(
        AccessUnitHeader::from_bytes(&au_cap).expect("at cap"),
        AccessUnitHeader {
            au_len: MAX_AU_PAYLOAD_BYTES as u32,
            frame_seq: u32::MAX,
            pts_us: u64::MAX,
            flags: UnitFlags::IDR.union(UnitFlags::CONFIG_ONLY),
        }
    );
    au_cap[0..4].copy_from_slice(&((MAX_AU_PAYLOAD_BYTES as u32) + 1).to_le_bytes());
    assert!(AccessUnitHeader::from_bytes(&au_cap).is_err());
    au_cap[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(AccessUnitHeader::from_bytes(&au_cap).is_err());

    // DeskRtDatagram AudioOpus empty payload and 1-over-cap payload rejected; exact cap accepted.
    assert!(DeskRtDatagram::AudioOpus {
        seq: u32::MAX,
        timestamp_48k: u32::MAX,
        capture_mono_us: u64::MAX,
        payload: Vec::new(),
    }
    .to_bytes()
    .is_err());
    let max_opus = DeskRtDatagram::AudioOpus {
        seq: u32::MAX,
        timestamp_48k: 0,
        capture_mono_us: u64::MAX,
        payload: vec![0x5a; glyph_media::wire::MAX_DESK_RT_DATAGRAM_BYTES - 17],
    };
    let max_opus_wire = max_opus.to_bytes().expect("exact max opus");
    assert_eq!(
        max_opus_wire.len(),
        glyph_media::wire::MAX_DESK_RT_DATAGRAM_BYTES
    );
    assert_eq!(DeskRtDatagram::from_bytes(&max_opus_wire), Ok(max_opus));
    assert!(DeskRtDatagram::AudioOpus {
        seq: 0,
        timestamp_48k: 0,
        capture_mono_us: 0,
        payload: vec![0x5a; glyph_media::wire::MAX_DESK_RT_DATAGRAM_BYTES - 16],
    }
    .to_bytes()
    .is_err());
    assert!(DeskRtDatagram::from_bytes(&vec![
        0x01;
        glyph_media::wire::MAX_DESK_RT_DATAGRAM_BYTES + 1
    ])
    .is_err());

    // Non-finite InputRelMotion (NaN, +inf, -inf) must be rejected on decode.
    for (dx, dy) in [
        (f32::NAN, 0.0),
        (0.0, f32::NAN),
        (f32::INFINITY, 1.0),
        (1.0, f32::NEG_INFINITY),
    ] {
        let raw = DeskRtDatagram::InputRelMotion { seq: 1, dx, dy }
            .to_bytes()
            .expect("encode non-finite");
        assert!(DeskRtDatagram::from_bytes(&raw).is_err());
    }

    // PairedControlMsg framing length limits (0, MAX_CTRL_MSG_BYTES + 1, u32::MAX) and clipboard cap.
    for bad_len in [0u32, (MAX_CTRL_MSG_BYTES as u32) + 1, u32::MAX] {
        let mut raw = Vec::new();
        raw.extend_from_slice(&bad_len.to_le_bytes());
        raw.extend_from_slice(b"{}");
        assert!(read_ctrl_msg(&mut Cursor::new(&raw)).is_err());
    }
    assert!(PairedControlMsg::clipboard_bounded(
        u64::MAX,
        "text/plain",
        "x".repeat(MAX_CLIPBOARD_CTRL_BYTES)
    )
    .is_ok());
    assert_eq!(
        PairedControlMsg::clipboard_bounded(
            u64::MAX,
            "text/plain",
            "x".repeat(MAX_CLIPBOARD_CTRL_BYTES + 1)
        ),
        Err(MAX_CLIPBOARD_CTRL_BYTES + 1)
    );
    // RawBgraCodec extreme codec_id / header pairing sanity check.
    let mut raw_enc = RawBgraCodec::new();
    MediaEncoder::configure(
        &mut raw_enc,
        MediaEncoderConfig {
            codec_id: CodecId::Raw,
            width: 2,
            height: 2,
            ..MediaEncoderConfig::default()
        },
    )
    .expect("raw cfg");
    let raw_unit = raw_enc
        .encode(&make_bgra_frame(2, 2, [1, 2, 3, 255], u64::MAX))
        .expect("raw enc")
        .remove(0);
    let raw_wire = encode_gop_stream_new(valid_hdr, &raw_unit).expect("raw stream_new");
    let (dec_hdr, dec_unit) = parse_gop_stream_new(&raw_wire).expect("parse raw");
    assert_eq!(dec_hdr, valid_hdr);
    assert_eq!(dec_unit.pts_us, u64::MAX);

    // ── Tape PBT over all wire codecs, boundaries, and adversarial corruptions ──────────────────
    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "gop_header_layout_and_roundtrip");
    tmpl.expect(ReachKind::Always, "gop_header_rejects_bad_fields");
    tmpl.expect(ReachKind::Always, "au_and_stream_new_roundtrip");
    tmpl.expect(ReachKind::Always, "au_rejects_truncation_and_trailing");
    tmpl.expect(ReachKind::Always, "rt_datagram_roundtrip_and_bounds");
    tmpl.expect(ReachKind::Always, "ctrl_msg_roundtrip_and_framing");
    tmpl.expect(ReachKind::Always, "adversarial_bytes_never_panic");
    tmpl.expect(ReachKind::Sometimes, "hit_u32_max_gop_and_seq");
    tmpl.expect(ReachKind::Sometimes, "hit_u64_max_pts_or_hash");

    let sim = simulate(
        &TrialOptions {
            name: "wire_codecs_extremes_and_corruption".to_owned(),
            seed: 0x51a0_0004,
            trials: 160,
            shrink_replays: 400,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            // 1. GopStreamHeader exact LE layout + round-trip + rejection of every bad field.
            let hdr = GopStreamHeader {
                version: MEDIA_WIRE_VERSION,
                kind: MEDIA_STREAM_KIND_GOP,
                session_id: pick_extreme_u32(tape),
                gop_id: pick_extreme_u32(tape),
                codec_id: pick_codec_id(tape),
                color_info: pick_color_info(tape),
                width: pick_nonzero_u16(tape),
                height: pick_nonzero_u16(tape),
            };
            let hdr_bytes = hdr.to_bytes();
            let layout_ok = hdr_bytes.len() == GOP_STREAM_HEADER_LEN
                && hdr_bytes[0] == MEDIA_WIRE_VERSION
                && hdr_bytes[1] == MEDIA_STREAM_KIND_GOP
                && hdr_bytes[2..6] == hdr.session_id.to_le_bytes()
                && hdr_bytes[6..10] == hdr.gop_id.to_le_bytes()
                && hdr_bytes[10] == hdr.codec_id.to_u8()
                && hdr_bytes[11] == hdr.color_info.to_u8()
                && hdr_bytes[12..14] == hdr.width.to_le_bytes()
                && hdr_bytes[14..16] == hdr.height.to_le_bytes()
                && GopStreamHeader::from_bytes(&hdr_bytes) == Ok(hdr);
            rt.always("gop_header_layout_and_roundtrip", layout_ok);

            let trunc_hdr = tape.pick(GOP_STREAM_HEADER_LEN as u64) as usize;
            let mut bad_ver = hdr_bytes;
            bad_ver[0] = if bad_ver[0] == 1 { 2 } else { 0 };
            let mut bad_kind = hdr_bytes;
            bad_kind[1] = if bad_kind[1] == 1 { 0 } else { 2 };
            let mut bad_w = hdr_bytes;
            bad_w[12..14].copy_from_slice(&0u16.to_le_bytes());
            let mut bad_h = hdr_bytes;
            bad_h[14..16].copy_from_slice(&0u16.to_le_bytes());
            rt.always(
                "gop_header_rejects_bad_fields",
                GopStreamHeader::from_bytes(&hdr_bytes[..trunc_hdr]).is_err()
                    && GopStreamHeader::from_bytes(&bad_ver).is_err()
                    && GopStreamHeader::from_bytes(&bad_kind).is_err()
                    && GopStreamHeader::from_bytes(&bad_w).is_err()
                    && GopStreamHeader::from_bytes(&bad_h).is_err(),
            );

            // 2. AccessUnitHeader + encode_au/parse_au + encode_gop_stream_new/parse_gop_stream_new.
            let payload = tape.bytes(48);
            let flags = UnitFlags::from_bits(tape.pick(4) as u8);
            let unit = EncodedUnit {
                codec_id: hdr.codec_id,
                gop_id: hdr.gop_id,
                frame_seq: pick_extreme_u32(tape),
                pts_us: pick_extreme_u64(tape),
                flags,
                payload,
            };
            rt.sometimes(
                "hit_u32_max_gop_and_seq",
                hdr.gop_id == u32::MAX || unit.frame_seq == u32::MAX,
            );
            rt.sometimes("hit_u64_max_pts_or_hash", unit.pts_us == u64::MAX);

            let au_hdr = AccessUnitHeader {
                au_len: unit.payload.len() as u32,
                frame_seq: unit.frame_seq,
                pts_us: unit.pts_us,
                flags: unit.flags,
            };
            let au_hdr_bytes = au_hdr.to_bytes();
            let au_wire = encode_au(&unit).expect("encode_au");
            let new_wire = encode_gop_stream_new(hdr, &unit).expect("encode_gop_stream_new");
            let au_ok = au_hdr_bytes.len() == AU_HEADER_LEN
                && au_hdr_bytes[0..4] == au_hdr.au_len.to_le_bytes()
                && au_hdr_bytes[4..8] == au_hdr.frame_seq.to_le_bytes()
                && au_hdr_bytes[8..16] == au_hdr.pts_us.to_le_bytes()
                && au_hdr_bytes[16] == au_hdr.flags.bits()
                && AccessUnitHeader::from_bytes(&au_hdr_bytes) == Ok(au_hdr)
                && parse_au(&au_wire, hdr.codec_id, hdr.gop_id) == Ok(unit.clone())
                && parse_gop_stream_new(&new_wire) == Ok((hdr, unit.clone()));
            rt.always("au_and_stream_new_roundtrip", au_ok);

            // Truncated AU / StreamNew AND trailing garbage MUST both be rejected.
            let cut_au = tape.pick(au_wire.len() as u64) as usize;
            let cut_new = tape.pick(new_wire.len() as u64) as usize;
            let mut extra_au = au_wire.clone();
            extra_au.push(0x42);
            let mut extra_new = new_wire.clone();
            extra_new.push(0x42);
            // Reserved bits in au_flags byte mask cleanly without panicking.
            let mut reserved_flags = au_hdr_bytes;
            reserved_flags[16] |= 0xfc;
            let masked_ok =
                AccessUnitHeader::from_bytes(&reserved_flags).is_ok_and(|h| h.flags == unit.flags);
            rt.always(
                "au_rejects_truncation_and_trailing",
                parse_au(&au_wire[..cut_au], hdr.codec_id, hdr.gop_id).is_err()
                    && parse_gop_stream_new(&new_wire[..cut_new]).is_err()
                    && parse_au(&extra_au, hdr.codec_id, hdr.gop_id).is_err()
                    && parse_gop_stream_new(&extra_new).is_err()
                    && masked_ok,
            );

            // 3. DeskRtDatagram round-trip across all 6 variants + exact lengths + truncation/extra.
            let dgram = match tape.pick(6) {
                0 => {
                    let mut p = tape.bytes(32);
                    if p.is_empty() {
                        p.push(0xaa);
                    }
                    DeskRtDatagram::AudioOpus {
                        seq: pick_extreme_u32(tape),
                        timestamp_48k: pick_extreme_u32(tape),
                        capture_mono_us: pick_extreme_u64(tape),
                        payload: p,
                    }
                }
                1 => DeskRtDatagram::CursorPos {
                    seq: pick_extreme_u32(tape),
                    x_norm_u16: pick_extreme_u16(tape),
                    y_norm_u16: pick_extreme_u16(tape),
                    visible: tape.bool(),
                    shape_hash: pick_extreme_u64(tape),
                },
                2 => DeskRtDatagram::InputRelMotion {
                    seq: pick_extreme_u32(tape),
                    dx: pick_finite_f32(tape),
                    dy: pick_finite_f32(tape),
                },
                3 => DeskRtDatagram::ClockPing {
                    ping_id: pick_extreme_u32(tape),
                    t0_us: pick_extreme_u64(tape),
                    t1_us: pick_extreme_u64(tape),
                },
                4 => DeskRtDatagram::ClockPong {
                    ping_id: pick_extreme_u32(tape),
                    t0_us: pick_extreme_u64(tape),
                    t1_us: pick_extreme_u64(tape),
                },
                _ => {
                    let mut primary = tape.bytes(32);
                    if primary.is_empty() {
                        primary.push(0xaa);
                    }
                    let red_count = tape.pick(4) as usize;
                    let mut redundant = Vec::with_capacity(red_count);
                    for _ in 0..red_count {
                        let mut r = tape.bytes(32);
                        if r.is_empty() {
                            r.push(0x55);
                        }
                        redundant.push(r);
                    }
                    DeskRtDatagram::AudioOpusRed {
                        seq: pick_extreme_u32(tape),
                        timestamp_48k: pick_extreme_u32(tape),
                        capture_mono_us: pick_extreme_u64(tape),
                        primary,
                        redundant,
                    }
                }
            };
            let dg_wire = dgram.to_bytes().expect("dgram to_bytes");
            let dg_decoded = DeskRtDatagram::from_bytes(&dg_wire).expect("dgram from_bytes");
            let expected_len_ok = match &dgram {
                DeskRtDatagram::AudioOpus { payload, .. } => dg_wire.len() == 17 + payload.len(),
                DeskRtDatagram::AudioOpusRed {
                    primary, redundant, ..
                } => {
                    dg_wire.len()
                        == glyph_media::wire::AUDIO_OPUS_RED_HEADER_LEN
                            + 2
                            + primary.len()
                            + redundant.iter().map(|r| 2 + r.len()).sum::<usize>()
                }
                DeskRtDatagram::CursorPos { .. } => dg_wire.len() == 18,
                DeskRtDatagram::InputRelMotion { .. } => dg_wire.len() == 13,
                DeskRtDatagram::ClockPing { .. } | DeskRtDatagram::ClockPong { .. } => {
                    dg_wire.len() == 21
                }
            };
            let is_fixed_size = !matches!(dgram, DeskRtDatagram::AudioOpus { .. });
            let dg_cut = tape.pick(if is_fixed_size {
                dg_wire.len() as u64
            } else {
                18
            }) as usize;
            let mut dg_extra = dg_wire.clone();
            dg_extra.push(0x00);
            let mut dg_bad_tag = dg_wire.clone();
            dg_bad_tag[0] = tape.uint_span(7, 255) as u8;
            let bounds_ok = expected_len_ok
                && dg_decoded == dgram
                && DeskRtDatagram::from_bytes(&dg_wire[..dg_cut]).is_err()
                && (!is_fixed_size || DeskRtDatagram::from_bytes(&dg_extra).is_err())
                && DeskRtDatagram::from_bytes(&dg_bad_tag).is_err();
            rt.always("rt_datagram_roundtrip_and_bounds", bounds_ok);

            // 4. PairedControlMsg multi-message stream round-trip + truncation rejection.
            let msg_a = pick_paired_ctrl_msg(tape);
            let msg_b = pick_paired_ctrl_msg(tape);
            let mut ctrl_buf = Vec::new();
            write_ctrl_msg(&mut ctrl_buf, &msg_a).expect("write msg_a");
            let split_at = ctrl_buf.len();
            write_ctrl_msg(&mut ctrl_buf, &msg_b).expect("write msg_b");
            let mut cur = Cursor::new(ctrl_buf.as_slice());
            let got_a = read_ctrl_msg(&mut cur).expect("read msg_a");
            let got_b = read_ctrl_msg(&mut cur).expect("read msg_b");
            let eof_after = read_ctrl_msg(&mut cur).is_err();
            let cut_ctrl = tape.pick(split_at as u64) as usize;
            let trunc_ctrl_err = read_ctrl_msg(&mut Cursor::new(&ctrl_buf[..cut_ctrl])).is_err();
            rt.always(
                "ctrl_msg_roundtrip_and_framing",
                got_a == msg_a && got_b == msg_b && eof_after && trunc_ctrl_err,
            );

            // 5. Arbitrary adversarial bytes fed to every parser MUST NEVER panic.
            let junk = tape.bytes(64);
            let _ = GopStreamHeader::from_bytes(&junk);
            let _ = AccessUnitHeader::from_bytes(&junk);
            let _ = parse_au(&junk, hdr.codec_id, hdr.gop_id);
            let _ = parse_gop_stream_new(&junk);
            let _ = DeskRtDatagram::from_bytes(&junk);
            let _ = read_ctrl_msg(&mut Cursor::new(junk.as_slice()));
            if !junk.is_empty() {
                let _ = DataFrame::decode_payload(junk[0], &junk[1..]);
            }
            rt.always("adversarial_bytes_never_panic", true);
        },
    );

    sim.verdict.assert_ok();
    sim.reach.assert_all();
}

// ── Promise 5: PliRateLimiter bounds bursts without starving legitimate recovery ────────────────

/// Independent `u128`-nanosecond reference oracle for [`PliRateLimiter`].
///
/// Computes `max(250 ms, 2 * srtt)` in pure `u128` nanoseconds (never sharing `PliRateLimiter`'s
/// `Duration::saturating_mul` or `Instant::saturating_duration_since`) and tracks `last_granted_ns`
/// explicitly to prove exact equivalence, burst ceilings, and zero starvation after denied bursts
/// or RTT drops.
struct PliOracle {
    last_granted_ns: Option<u128>,
    grants: u64,
}

impl PliOracle {
    const FLOOR_NS: u128 = 250_000_000;

    fn new() -> Self {
        Self {
            last_granted_ns: None,
            grants: 0,
        }
    }

    fn min_gap_ns(srtt: Duration) -> u128 {
        let doubled = srtt.as_nanos().saturating_mul(2);
        let max_dur_ns = Duration::MAX.as_nanos();
        Self::FLOOR_NS.max(doubled.min(max_dur_ns))
    }

    fn try_acquire(&mut self, now_ns: u128, srtt: Duration) -> bool {
        let gap = Self::min_gap_ns(srtt);
        if let Some(prev) = self.last_granted_ns {
            if now_ns < prev || (now_ns - prev) < gap {
                return false;
            }
        }
        self.last_granted_ns = Some(now_ns);
        self.grants += 1;
        true
    }
}

/// Promise 5: `PliRateLimiter` (and `MediaGopReceiver`'s SRTT-driven PLI pacing) bounds PLI
/// bursts to `interval >= max(250 ms, 2 * srtt)` under arbitrary RTT/timestamp schedules without
/// ever starving legitimate recovery requests.
///
/// Method: Deterministic `Tape` + `ReachTracker` differential PBT (`glyph_verify::simulate`) with
/// ShortLex shrinking comparing real `PliRateLimiter` against an independent `u128`-nanosecond
/// reference oracle across zero-delta bursts, exact `min_interval - 1ns` vs `min_interval`
/// boundaries, non-monotonic backward timestamps, rising/falling SRTTs, and `Duration::MAX`, plus
/// explicit burst-count ceiling, anti-starvation probing, and real `MediaGopReceiver`
/// `PathTelemetry` SRTT integration.
#[test]
fn pli_rate_limiter_bounds_bursts_under_arbitrary_rtt_and_timestamps_without_starving_recovery() {
    // Overflow-safe saturating extremes on `PliRateLimiter::min_interval`.
    assert_eq!(
        PliRateLimiter::min_interval(Duration::ZERO),
        PLI_MIN_INTERVAL
    );
    assert_eq!(
        PliRateLimiter::min_interval(Duration::from_millis(125)),
        PLI_MIN_INTERVAL
    );
    assert_eq!(
        PliRateLimiter::min_interval(Duration::from_millis(125) + Duration::from_nanos(1)),
        Duration::from_millis(250) + Duration::from_nanos(2)
    );
    assert_eq!(PliRateLimiter::min_interval(Duration::MAX), Duration::MAX);
    assert_eq!(
        PliRateLimiter::min_interval(Duration::from_secs(u64::MAX / 2 + 1)),
        Duration::MAX
    );

    let mut tmpl = ReachTracker::new();
    tmpl.expect(ReachKind::Always, "min_interval_matches_oracle");
    tmpl.expect(ReachKind::Always, "try_acquire_matches_oracle");
    tmpl.expect(ReachKind::Always, "denied_burst_never_starves_recovery");
    tmpl.expect(ReachKind::Always, "monotonic_burst_ceiling_holds");
    tmpl.expect(ReachKind::Always, "receiver_telemetry_srtt_paces_pli");
    tmpl.expect(ReachKind::Sometimes, "hit_exact_minus_1ns_denied");
    tmpl.expect(ReachKind::Sometimes, "hit_exact_boundary_granted");
    tmpl.expect(ReachKind::Sometimes, "hit_backward_timestamp_denied");
    tmpl.expect(ReachKind::Sometimes, "hit_srtt_drop_immediate_recovery");
    tmpl.expect(ReachKind::Sometimes, "hit_high_srtt_above_floor");

    let sim = simulate(
        &TrialOptions {
            name: "pli_rate_limiter_pacing".to_owned(),
            seed: 0x51a0_0005,
            trials: 128,
            shrink_replays: 400,
            ..TrialOptions::default()
        },
        &tmpl,
        |tape, rt| {
            let base = Instant::now();
            let mut limiter = PliRateLimiter::new();
            let mut oracle = PliOracle::new();

            // 1. Arbitrary schedule (zero-delta bursts, boundary +/- 1ns, backward jumps, huge
            //    jumps, rising/falling SRTTs, Duration::MAX).
            let mut cur_ns: u64 = tape.uint_span(0, 1_000_000);
            let steps = tape.uint_span(12, 36) as usize;
            for _ in 0..steps {
                let srtt = match tape.pick(10) {
                    0 => Duration::ZERO,
                    1 => Duration::from_millis(10),
                    2 => Duration::from_millis(125),
                    3 => Duration::from_millis(125) + Duration::from_nanos(1),
                    4 => Duration::from_millis(200),
                    5 => Duration::from_millis(600),
                    6 => Duration::from_secs(5),
                    7 => Duration::MAX,
                    8 => Duration::from_micros(tape.uint_span(0, 2_000_000)),
                    _ => Duration::from_nanos(tape.uint_span(0, 600_000_000)),
                };
                let got_min = PliRateLimiter::min_interval(srtt);
                rt.always(
                    "min_interval_matches_oracle",
                    got_min.as_nanos() == PliOracle::min_gap_ns(srtt),
                );
                rt.sometimes(
                    "hit_high_srtt_above_floor",
                    srtt > Duration::from_millis(125) && srtt < Duration::from_secs(10),
                );

                // Choose timestamp relative to last grant or current time.
                let min_gap_u64 = got_min.as_nanos().min(u128::from(u64::MAX / 4)) as u64;
                let next_ns: u64 = match tape.pick(7) {
                    // Zero-delta burst at exact same Instant.
                    0 => cur_ns,
                    // Exact `last_granted + min_gap - 1ns` (must deny!).
                    1 => {
                        if let Some(prev) = oracle.last_granted_ns {
                            let target =
                                prev.saturating_add(u128::from(min_gap_u64.saturating_sub(1)));
                            target.min(u128::from(u64::MAX / 2)) as u64
                        } else {
                            cur_ns
                        }
                    }
                    // Exact `last_granted + min_gap` (must grant!).
                    2 => {
                        if let Some(prev) = oracle.last_granted_ns {
                            let target = prev.saturating_add(u128::from(min_gap_u64));
                            target.min(u128::from(u64::MAX / 2)) as u64
                        } else {
                            cur_ns
                        }
                    }
                    // Non-monotonic backward timestamp (must deny and never move last_sent!).
                    3 => cur_ns.saturating_sub(tape.uint_span(1, 500_000_000)),
                    // Small sub-interval advance.
                    4 => cur_ns.saturating_add(tape.uint_span(1, 100_000_000)),
                    // Moderate advance (around 250ms..1s).
                    5 => cur_ns.saturating_add(tape.uint_span(200_000_000, 1_500_000_000)),
                    // Large jump (seconds).
                    _ => cur_ns.saturating_add(tape.uint_span(1_000_000_000, 15_000_000_000)),
                };
                cur_ns = next_ns;

                let prev_grant = oracle.last_granted_ns;
                let now = base + Duration::from_nanos(cur_ns);
                let got = limiter.try_acquire(now, srtt);
                let exp = oracle.try_acquire(u128::from(cur_ns), srtt);
                rt.always("try_acquire_matches_oracle", got == exp);

                if let Some(prev) = prev_grant {
                    let gap = PliOracle::min_gap_ns(srtt);
                    rt.sometimes(
                        "hit_exact_minus_1ns_denied",
                        !got && u128::from(cur_ns) == prev.saturating_add(gap.saturating_sub(1)),
                    );
                    rt.sometimes(
                        "hit_exact_boundary_granted",
                        got && u128::from(cur_ns) == prev.saturating_add(gap),
                    );
                    rt.sometimes(
                        "hit_backward_timestamp_denied",
                        !got && u128::from(cur_ns) < prev,
                    );
                }
            }

            // 2. Explicit anti-starvation check: after a denied burst under high SRTT followed by
            //    SRTT dropping, legitimate recovery succeeds at exact `prev + min_interval(new_srtt)`
            //    (denied attempts NEVER pushed `last_sent` forward!).
            let high_srtt = Duration::from_millis(400); // min_gap = 800ms
            let low_srtt = Duration::from_millis(50); // min_gap = 250ms
            let mut starv_lim = PliRateLimiter::new();
            let t_start = base + Duration::from_secs(100);
            let mut anti_starv_ok = starv_lim.try_acquire(t_start, high_srtt);
            // Hammer 10 denied bursts inside the cooldown window (including 200ms, 249ms, backward).
            for ms in [0u64, 1, 50, 100, 200, 240, 249] {
                anti_starv_ok &=
                    !starv_lim.try_acquire(t_start + Duration::from_millis(ms), low_srtt);
            }
            anti_starv_ok &= !starv_lim.try_acquire(t_start - Duration::from_millis(10), low_srtt);
            // Still denied at 250ms - 1ns under low_srtt, and immediately granted at exact 250ms!
            anti_starv_ok &= !starv_lim.try_acquire(
                t_start + PLI_MIN_INTERVAL - Duration::from_nanos(1),
                low_srtt,
            );
            let granted_after_drop = starv_lim.try_acquire(t_start + PLI_MIN_INTERVAL, low_srtt);
            anti_starv_ok &= granted_after_drop;
            rt.always("denied_burst_never_starves_recovery", anti_starv_ok);
            rt.sometimes("hit_srtt_drop_immediate_recovery", granted_after_drop);

            // 3. Monotonic burst-rate ceiling check: across a monotonic window of span `W` with
            //    minimum SRTT `srtt_floor`, total grants K MUST satisfy:
            //    (K - 1) * min_interval(srtt_floor) <= W.
            let srtt_floor_ms = tape.uint_span(0, 400);
            let srtt_floor = Duration::from_millis(srtt_floor_ms);
            let min_gap_ns = PliOracle::min_gap_ns(srtt_floor);
            let mut burst_lim = PliRateLimiter::new();
            let mut t_ns: u64 = 0;
            let mut grants: u64 = 0;
            let burst_steps = tape.uint_span(16, 48) as usize;
            for _ in 0..burst_steps {
                t_ns = t_ns.saturating_add(tape.uint_span(0, 200_000_000));
                let extra_srtt = Duration::from_millis(tape.uint_span(0, 200));
                if burst_lim.try_acquire(base + Duration::from_nanos(t_ns), srtt_floor + extra_srtt)
                {
                    grants += 1;
                }
            }
            let ceiling_ok = grants == 0
                || u128::from(grants - 1).saturating_mul(min_gap_ns) <= u128::from(t_ns);
            rt.always("monotonic_burst_ceiling_holds", ceiling_ok);

            // 4. Real MediaGopReceiver PathTelemetry SRTT -> PLI pacing integration (including
            //    wrapped `last_good_gop = u32::MAX` carried in the emitted Pli message!).
            let srtt_us = tape.uint_span(150_000, 450_000) as u32; // 150..450 ms -> 2*srtt > 250ms
            let expected_gap =
                PliRateLimiter::min_interval(Duration::from_micros(u64::from(srtt_us)));
            let mut rx = MediaGopReceiver::new();
            let mut dec = SpyDecoder::new();
            // Deliver one wrapped GOP at u32::MAX so `last_good_gop == u32::MAX`.
            let mut enc = new_custom_encoder(TEST_W, TEST_H, 60);
            let mut unit = enc
                .encode(&make_bgra_frame(TEST_W, TEST_H, [7, 8, 9, 255], 1))
                .expect("enc")
                .remove(0);
            unit.gop_id = u32::MAX;
            unit.frame_seq = u32::MAX;
            let hdr = GopStreamHeader {
                version: MEDIA_WIRE_VERSION,
                kind: MEDIA_STREAM_KIND_GOP,
                session_id: 33,
                gop_id: u32::MAX,
                codec_id: MediaEncoder::codec_id(&enc),
                color_info: MediaColorInfo::Srgb,
                width: TEST_W,
                height: TEST_H,
            };
            let t_rx = base + Duration::from_secs(200);
            let _ = rx.on_data_frame(
                DataFrame::PathTelemetry(healthy_telemetry(srtt_us)),
                &mut dec,
                t_rx,
            );
            let _ = rx.on_data_frame(
                DataFrame::StreamNew(encode_gop_stream_new(hdr, &unit).expect("encode")),
                &mut dec,
                t_rx,
            );
            let pli1 = rx.on_reveal(&mut dec, t_rx);
            let pli_too_soon =
                rx.on_reveal(&mut dec, t_rx + expected_gap - Duration::from_nanos(1));
            let pli2 = rx.on_reveal(&mut dec, t_rx + expected_gap);
            let rx_pli_ok = rx.srtt() == Duration::from_micros(u64::from(srtt_us))
                && matches!(
                    pli1,
                    Some(PairedControlMsg::Pli {
                        last_good_gop: u32::MAX,
                        ..
                    })
                )
                && pli_too_soon.is_none()
                && matches!(
                    pli2,
                    Some(PairedControlMsg::Pli {
                        last_good_gop: u32::MAX,
                        ..
                    })
                );
            rt.always("receiver_telemetry_srtt_paces_pli", rx_pli_ok);
        },
    );

    sim.verdict.assert_ok();
    sim.reach.assert_all();
}
