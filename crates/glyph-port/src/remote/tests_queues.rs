//! Inbound `RemoteEventQueue` and prioritized outbound `OutboundChannel` tests.

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::{
    ColorSpace, Modifiers, MouseButton, PixelBatch, PixelFormat, PixelRectUpdate, SurfaceInput,
};

use super::protocol::{OUTBOUND_CONTROL_CAP, OUTBOUND_INPUT_CAP};
use super::queue::{OutboundChannel, PushBatchOutcome, RemoteEventQueue};
use super::tests_support::sample_batch_raw;
use super::*;

/// Phase 2c Check (5) — Control starvation immunity + mutation-killing input coalescing/cap:
/// Flooding 1,000 `PointerMotion` events while `OutboundChannel` is backed up MUST drop
/// ZERO `BatchAck`, `Configure`, `Visibility`, or `Close` packets, MUST coalesce consecutive
/// `PointerMotion`s, and MUST strictly enforce `OUTBOUND_INPUT_CAP` (256) evicting motions
/// before discrete buttons.
#[test]
fn pointer_motion_flood_drops_zero_batch_ack_configure_visibility_or_close() {
    let out = OutboundChannel::default();

    // Interleave 1,000 PointerMotion events (including non-consecutive bursts separated by
    // discrete PointerButton events to force queue saturation past OUTBOUND_INPUT_CAP = 256)
    // alongside BatchAck, Configure, Visibility, and finally Close — with no reader draining yet!
    let mut expected_configures = Vec::new();
    let mut expected_visibilities = Vec::new();

    for i in 0u32..1_000 {
        assert!(out.push(RemotePacket::Input {
            event: SurfaceInput::PointerMotion {
                x: i as f32,
                y: (i * 2) as f32,
                mods: Modifiers::default(),
            },
        }));
        if i % 10 == 0 {
            // Break consecutive-motion coalescing periodically so input queue hits capacity.
            assert!(out.push(RemotePacket::Input {
                event: SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: (i % 20) == 0,
                    x: i as f32,
                    y: 0.0,
                    mods: Modifiers::default(),
                },
            }));
        }
        if i % 100 == 0 {
            assert!(out.push(RemotePacket::BatchAck {
                last_batch_seq: i + 1,
                window: None,
            }));
        }
        if i == 250 || i == 750 {
            let pkt = RemotePacket::Configure {
                serial: u64::from(i),
                width: 800 + i,
                height: 600,
                scale_fp8: 512,
            };
            expected_configures.push(pkt.clone());
            assert!(out.push(pkt));
        }
        if i == 300 || i == 900 {
            let pkt = RemotePacket::Visibility { visible: i == 900 };
            expected_visibilities.push(pkt.clone());
            assert!(out.push(pkt));
        }
    }
    assert!(out.push(RemotePacket::Close));

    let mut drained = Vec::new();
    while let Some(pkt) = out.try_pop() {
        drained.push(pkt);
    }

    // BatchAck coalesces atomically and drains FIRST with the latest sequence number.
    assert_eq!(
        drained.first(),
        Some(&RemotePacket::BatchAck {
            last_batch_seq: 901,
            window: None,
        }),
        "atomic BatchAck must drain first with latest batch_seq: {:?}",
        drained.first()
    );

    let got_configures: Vec<_> = drained
        .iter()
        .filter(|p| matches!(p, RemotePacket::Configure { .. }))
        .cloned()
        .collect();
    assert_eq!(got_configures, expected_configures);

    let got_visibilities: Vec<_> = drained
        .iter()
        .filter(|p| matches!(p, RemotePacket::Visibility { .. }))
        .cloned()
        .collect();
    assert_eq!(got_visibilities, expected_visibilities);

    assert_eq!(
        drained.last(),
        Some(&RemotePacket::Close),
        "Close must never be dropped and must drain last"
    );

    // Mutation-killing checks for PointerMotion coalescing + OUTBOUND_INPUT_CAP (256) +
    // motion-first eviction:
    let drained_inputs: Vec<&SurfaceInput> = drained
        .iter()
        .filter_map(|p| match p {
            RemotePacket::Input { event } => Some(event),
            _ => None,
        })
        .collect();
    assert!(
        drained_inputs.len() <= OUTBOUND_INPUT_CAP,
        "queued inputs {} must never exceed OUTBOUND_INPUT_CAP ({OUTBOUND_INPUT_CAP})",
        drained_inputs.len()
    );
    let drained_buttons = drained_inputs
        .iter()
        .filter(|e| matches!(e, SurfaceInput::PointerButton { .. }))
        .count();
    assert_eq!(
        drained_buttons, 100,
        "all 100 discrete PointerButton events must survive motion flood"
    );

    // 50 consecutive PointerMotions MUST coalesce into exactly 1 with the final coordinates.
    let coalesce_ch = OutboundChannel::default();
    for i in 0u32..50 {
        assert!(coalesce_ch.push(RemotePacket::Input {
            event: SurfaceInput::PointerMotion {
                x: i as f32,
                y: (i * 3) as f32,
                mods: Modifiers::default(),
            },
        }));
    }
    let mut coalesced = Vec::new();
    while let Some(pkt) = coalesce_ch.try_pop() {
        coalesced.push(pkt);
    }
    assert_eq!(
        coalesced.len(),
        1,
        "50 consecutive PointerMotions must coalesce to 1"
    );
    assert!(matches!(
        coalesced[0],
        RemotePacket::Input {
            event: SurfaceInput::PointerMotion { x, y, .. }
        } if (x - 49.0).abs() < f32::EPSILON && (y - 147.0).abs() < f32::EPSILON
    ));

    // 200 interleaved (PointerMotion, PointerButton) pairs (= 400 events > 256 cap) MUST
    // cap at exact OUTBOUND_INPUT_CAP = 256 while preserving ALL 200 discrete buttons!
    let cap_ch = OutboundChannel::default();
    for i in 0u32..200 {
        assert!(cap_ch.push(RemotePacket::Input {
            event: SurfaceInput::PointerMotion {
                x: i as f32,
                y: 0.0,
                mods: Modifiers::default(),
            },
        }));
        assert!(cap_ch.push(RemotePacket::Input {
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: (i % 2) == 0,
                x: i as f32,
                y: 0.0,
                mods: Modifiers::default(),
            },
        }));
    }
    let mut capped = Vec::new();
    while let Some(pkt) = cap_ch.try_pop() {
        capped.push(pkt);
    }
    assert_eq!(
        capped.len(),
        OUTBOUND_INPUT_CAP,
        "400 interleaved inputs must cap at OUTBOUND_INPUT_CAP = {OUTBOUND_INPUT_CAP}"
    );
    let kept_buttons = capped
        .iter()
        .filter(|p| {
            matches!(
                p,
                RemotePacket::Input {
                    event: SurfaceInput::PointerButton { .. }
                }
            )
        })
        .count();
    assert_eq!(
        kept_buttons, 200,
        "PointerMotion eviction must preserve all 200 discrete PointerButton events"
    );
}

#[test]
fn remote_event_queue_full_frame_supersedes_preserving_max_ack_and_overflow_requests_full() {
    let mut q = RemoteEventQueue::default();

    // Patch 1..=3 stay in strict FIFO order (never dropping disjoint deltas).
    for seq in 1u32..=3 {
        let b = decode_tile_batch(
            TileBatch {
                batch_seq: seq,
                surface_gen: 1,
                layer: 0,
                ack_configure: u64::from(seq * 10),
                surface_w: 4,
                surface_h: 4,
                scale_fp8: 256,
                format: PixelFormat::Rgba8,
                color_space: ColorSpace::Srgb,
                full_frame: false,
                premultiplied: false,
                rects: vec![TileRect {
                    x: seq as u16 - 1,
                    y: 0,
                    w: 1,
                    h: 1,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![seq as u8, 0, 0, 255],
                }],
            },
            MAX_RING_DIM,
        )
        .unwrap();
        assert!(matches!(q.push_batch(b), PushBatchOutcome::Queued));
    }

    // A FULL_FRAME supersedes all 3 older patches while preserving max(ack_configure) = 30.
    let full = decode_tile_batch(
        TileBatch {
            batch_seq: 4,
            surface_gen: 2,
            layer: 0,
            ack_configure: 0,
            surface_w: 4,
            surface_h: 4,
            scale_fp8: 256,
            format: PixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            full_frame: true,
            premultiplied: false,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: vec![9, 9, 9, 255],
            }],
        },
        MAX_RING_DIM,
    )
    .unwrap();
    assert!(matches!(q.push_batch(full), PushBatchOutcome::Queued));
    let drained = q.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        RemoteStreamEvent::Batch(b) => {
            assert_eq!(b.batch_seq, 4);
            assert!(b.full_frame);
            assert_eq!(b.ack_configure, Some(30));
        }
        other => panic!("expected Batch, got {other:?}"),
    }

    // Pushing > MAX_QUEUED_TILE_BATCHES patches triggers OverflowRequestFull (never drops 1 rect).
    for seq in 10u32..10 + (MAX_QUEUED_TILE_BATCHES as u32) {
        let p = decode_tile_batch(
            sample_batch_raw(seq, 2, 2, 2, vec![1; 16], false),
            MAX_RING_DIM,
        )
        .unwrap();
        assert!(matches!(q.push_batch(p), PushBatchOutcome::Queued));
    }
    let overflow_p = decode_tile_batch(
        sample_batch_raw(99, 2, 2, 2, vec![2; 16], false),
        MAX_RING_DIM,
    )
    .unwrap();
    assert!(matches!(
        q.push_batch(overflow_p),
        PushBatchOutcome::OverflowRequestFull
    ));
    // Further patches stay dropped while awaiting_full until a FULL_FRAME lands.
    let ignored_p = decode_tile_batch(
        sample_batch_raw(100, 2, 2, 2, vec![3; 16], false),
        MAX_RING_DIM,
    )
    .unwrap();
    assert!(matches!(
        q.push_batch(ignored_p),
        PushBatchOutcome::DroppedAwaitingFull
    ));
    assert!(q.drain().is_empty());
}

/// `I2` + `I9` tests:
/// 1. 3840x2160 FULL_FRAME + 400x240 follow-up patch BOTH queue & drain cleanly (no livelock!).
/// 2. 4096x4096 FULL_FRAME + 1x1 patch AND lone 4096x2100 patch BOTH succeed.
/// 3. Runaway multi-patch delta cap (4 × 9 MiB = 36 MiB > 32 MiB while count 4 < 8) trips
///    `OverflowRequestFull` (fails if the 32 MiB delta cap is removed!).
/// 4. `ack_configure` from dropped overflow & awaiting_full batches is preserved on recovery.
#[test]
fn retina_full_frame_plus_patch_succeeds_and_runaway_patch_cap_preserves_ack_configure() {
    let make_batch =
        |seq: u32, w: u32, h: u32, rw: u32, rh: u32, full: bool, ack: Option<u64>| PixelBatch {
            batch_seq: seq,
            surface_gen: 1,
            layer: 0,
            width: w,
            height: h,
            scale_fp8: 512,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            premultiplied: true,
            full_frame: full,
            ack_configure: ack,
            rects: vec![PixelRectUpdate {
                x: 0,
                y: 0,
                width: rw,
                height: rh,
                stride: rw * 4,
                data: vec![0u8; (rw as usize) * (rh as usize) * 4],
            }],
        };

    // 1. 3840x2160 FULL (~31.6 MiB) + 400x240 patch (~384 KiB) MUST both succeed!
    let mut q = RemoteEventQueue::default();
    assert!(matches!(
        q.push_batch(make_batch(1, 3840, 2160, 3840, 2160, true, Some(10))),
        PushBatchOutcome::Queued
    ));
    assert!(matches!(
        q.push_batch(make_batch(2, 3840, 2160, 400, 240, false, None)),
        PushBatchOutcome::Queued
    ));
    let drained = q.drain();
    assert_eq!(drained.len(), 2, "FULL + follow-up patch must both survive");

    // 2. 4096x4096 FULL (64 MiB) + 1x1 patch AND lone 4096x2100 patch (32.8 MiB) succeed!
    assert!(matches!(
        q.push_batch(make_batch(3, 4096, 4096, 4096, 4096, true, None)),
        PushBatchOutcome::Queued
    ));
    assert!(matches!(
        q.push_batch(make_batch(4, 4096, 4096, 1, 1, false, None)),
        PushBatchOutcome::Queued
    ));
    assert_eq!(q.drain().len(), 2);
    assert!(matches!(
        q.push_batch(make_batch(5, 4096, 4096, 4096, 2100, false, None)),
        PushBatchOutcome::Queued
    ));
    assert_eq!(q.drain().len(), 1);

    // 3. Mutation-killing 32 MiB runaway delta cap: 4 patches of 9 MiB (1536x1536x4 = 9 MiB)
    //    total 36 MiB > MAX_QUEUED_TILE_BYTES_DESKTOP (32 MiB) while count 4 < 8!
    let mut q2 = RemoteEventQueue::default();
    assert!(matches!(
        q2.push_batch(make_batch(10, 4096, 4096, 1536, 1536, false, Some(50))),
        PushBatchOutcome::Queued
    ));
    assert!(matches!(
        q2.push_batch(make_batch(11, 4096, 4096, 1536, 1536, false, Some(77))),
        PushBatchOutcome::Queued
    ));
    assert!(matches!(
        q2.push_batch(make_batch(12, 4096, 4096, 1536, 1536, false, None)),
        PushBatchOutcome::Queued
    ));
    assert!(
        matches!(
            q2.push_batch(make_batch(13, 4096, 4096, 1536, 1536, false, Some(88))),
            PushBatchOutcome::OverflowRequestFull
        ),
        "4th 9 MiB patch (36 MiB > 32 MiB cap, count 4 < 8) MUST trigger OverflowRequestFull"
    );
    // Dropped patch while awaiting_full carries ack 99 -> must ALSO be preserved!
    assert!(matches!(
        q2.push_batch(make_batch(14, 4096, 4096, 4, 4, false, Some(99))),
        PushBatchOutcome::DroppedAwaitingFull
    ));
    // Recovery FULL_FRAME with ack None MUST inherit max dropped ack_configure = Some(99)!
    assert!(matches!(
        q2.push_batch(make_batch(15, 16, 16, 16, 16, true, None)),
        PushBatchOutcome::Queued
    ));
    let rec = q2.drain();
    assert_eq!(rec.len(), 1);
    match &rec[0] {
        RemoteStreamEvent::Batch(b) => {
            assert_eq!(b.batch_seq, 15);
            assert_eq!(
                b.ack_configure,
                Some(99),
                "recovery FULL_FRAME must preserve max(ack_configure) across overflow/awaiting_full drops"
            );
        }
        other => panic!("expected Batch, got {other:?}"),
    }
}

/// `I6` regression test: 10,000 Pings (yielding 10,000 Pongs) + control flood stay strictly
/// bounded while preserving Ping-barrier ordering behind earlier control packets.
#[test]
fn outbound_control_queue_bounds_ten_thousand_pongs_and_preserves_barrier_order() {
    let ch = OutboundChannel::default();
    assert!(ch.push(RemotePacket::Visibility { visible: false }));
    assert!(ch.push(RemotePacket::SetPace { hz: 30 }));
    for nonce in 1u64..=10_000 {
        assert!(ch.push(RemotePacket::Pong { nonce }));
    }
    assert_eq!(
        ch.control_len(),
        3,
        "10,000 Pongs must coalesce to 1 slot behind Visibility and SetPace"
    );
    assert_eq!(
        ch.try_pop(),
        Some(RemotePacket::Visibility { visible: false })
    );
    assert_eq!(ch.try_pop(), Some(RemotePacket::SetPace { hz: 30 }));
    assert_eq!(ch.try_pop(), Some(RemotePacket::Pong { nonce: 10_000 }));
    assert_eq!(ch.try_pop(), None);

    // Flooding > OUTBOUND_CONTROL_CAP general control packets stays strictly bounded.
    for nonce in 1u64..=5_000 {
        assert!(ch.push(RemotePacket::Ping { nonce }));
    }
    assert!(
        ch.control_len() <= OUTBOUND_CONTROL_CAP,
        "control queue {} must stay <= OUTBOUND_CONTROL_CAP ({OUTBOUND_CONTROL_CAP})",
        ch.control_len()
    );
}

/// Promise: queued `Key { pressed: false }` releases are never evicted when `OutboundChannel`
/// saturates past `OUTBOUND_INPUT_CAP` with `Scroll`, key repeats, or non-repeat key presses.
#[test]
fn outbound_input_queue_preserves_key_releases_under_saturation() {
    let release_a = SurfaceInput::Key {
        key: "a".to_owned(),
        code: Some("KeyA".to_owned()),
        text: None,
        pressed: false,
        repeat: false,
        mods: Modifiers::default(),
    };

    let ch = OutboundChannel::default();
    assert!(ch.push(RemotePacket::Input {
        event: release_a.clone(),
    }));
    for i in 0..OUTBOUND_INPUT_CAP + 40 {
        let ev = match i % 3 {
            0 => SurfaceInput::Scroll {
                dx: 0.0,
                dy: i as f32,
                x: 1.0,
                y: 1.0,
                mods: Modifiers::default(),
            },
            1 => SurfaceInput::Key {
                key: "b".to_owned(),
                code: Some("KeyB".to_owned()),
                text: Some("b".to_owned()),
                pressed: true,
                repeat: true,
                mods: Modifiers::default(),
            },
            _ => SurfaceInput::Key {
                key: "c".to_owned(),
                code: Some("KeyC".to_owned()),
                text: Some("c".to_owned()),
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        };
        assert!(ch.push(RemotePacket::Input { event: ev }));
    }

    let mut drained = Vec::new();
    while let Some(pkt) = ch.try_pop() {
        drained.push(pkt);
    }
    assert_eq!(drained.len(), OUTBOUND_INPUT_CAP);
    assert!(
        drained.contains(&RemotePacket::Input { event: release_a }),
        "KeyA release must survive > OUTBOUND_INPUT_CAP discrete input saturation"
    );
}

/// Promise (tier 3): saturating `OutboundState` past `OUTBOUND_INPUT_CAP` with ONLY plain
/// non-repeat key presses (`pressed: true, repeat: false`; no `PointerMotion`, `Scroll`, or
/// repeats) evicts an older plain press and NEVER evicts a queued key release.
#[test]
fn outbound_input_queue_tier3_evicts_plain_key_press_before_key_release() {
    let release_a = SurfaceInput::Key {
        key: "a".to_owned(),
        code: Some("KeyA".to_owned()),
        text: None,
        pressed: false,
        repeat: false,
        mods: Modifiers::default(),
    };

    let ch = OutboundChannel::default();
    assert!(ch.push(RemotePacket::Input {
        event: release_a.clone(),
    }));
    for i in 0..(OUTBOUND_INPUT_CAP + 40) {
        assert!(ch.push(RemotePacket::Input {
            event: SurfaceInput::Key {
                key: format!("k{i}"),
                code: Some(format!("Key{i}")),
                text: Some("x".to_owned()),
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        }));
    }

    let mut drained = Vec::new();
    while let Some(pkt) = ch.try_pop() {
        drained.push(pkt);
    }
    assert_eq!(drained.len(), OUTBOUND_INPUT_CAP);
    assert_eq!(
        drained.first(),
        Some(&RemotePacket::Input { event: release_a }),
        "tier-3 eviction must preserve queued KeyA release ahead of plain key presses"
    );
    // Earliest plain press (`Key0`) must have been evicted to make room while `KeyA` release stayed.
    assert!(
        !drained.iter().any(|p| matches!(
            p,
            RemotePacket::Input {
                event: SurfaceInput::Key {
                    code: Some(c),
                    pressed: true,
                    ..
                }
            } if c == "Key0"
        )),
        "tier-3 eviction must evict the oldest plain key press"
    );
}

/// Promise (tier 3 pointer-button release protection): saturating `OutboundState` with ONLY
/// plain non-repeat presses preserves a queued `PointerButton { pressed: false }` release.
#[test]
fn outbound_input_queue_tier3_preserves_pointer_button_release_under_plain_press_saturation() {
    let button_release = SurfaceInput::PointerButton {
        button: MouseButton::Left,
        pressed: false,
        x: 12.0,
        y: 34.0,
        mods: Modifiers::default(),
    };

    let ch = OutboundChannel::default();
    assert!(ch.push(RemotePacket::Input {
        event: button_release.clone(),
    }));
    for i in 0..(OUTBOUND_INPUT_CAP + 40) {
        let ev = if i % 2 == 0 {
            SurfaceInput::Key {
                key: format!("k{i}"),
                code: Some(format!("Key{i}")),
                text: None,
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            }
        } else {
            SurfaceInput::PointerButton {
                button: MouseButton::Right,
                pressed: true,
                x: i as f32,
                y: 0.0,
                mods: Modifiers::default(),
            }
        };
        assert!(ch.push(RemotePacket::Input { event: ev }));
    }

    let mut drained = Vec::new();
    while let Some(pkt) = ch.try_pop() {
        drained.push(pkt);
    }
    assert_eq!(drained.len(), OUTBOUND_INPUT_CAP);
    assert_eq!(
        drained.first(),
        Some(&RemotePacket::Input {
            event: button_release
        }),
        "tier-3 eviction must never evict a queued PointerButton release"
    );
}

#[test]
fn remote_v2_tile_batch_layer_wire_roundtrip_and_per_layer_queue_isolation() {
    use std::io::Cursor;

    // 1. Wire roundtrip preserves non-zero `layer` and strips `ack_configure` on `layer != 0`.
    let overlay_pkt = RemotePacket::TileBatch(TileBatch {
        batch_seq: 9,
        surface_gen: 1,
        layer: 7,
        ack_configure: 42,
        surface_w: 8,
        surface_h: 8,
        scale_fp8: 256,
        format: PixelFormat::Bgra8,
        color_space: ColorSpace::Srgb,
        full_frame: true,
        premultiplied: true,
        rects: vec![TileRect {
            x: 0,
            y: 0,
            w: 8,
            h: 8,
            codec: FrameEncoding::Raw,
            solid_fill: true,
            payload: vec![1, 2, 3, 255],
        }],
    });
    let mut wire = Vec::new();
    write_packet(&mut wire, &overlay_pkt).expect("write overlay batch");
    let decoded_pkt = read_packet(&mut Cursor::new(&wire)).expect("read overlay batch");
    assert_eq!(decoded_pkt, overlay_pkt);
    let RemotePacket::TileBatch(tb) = decoded_pkt else {
        unreachable!();
    };
    let pb = decode_tile_batch(tb, MAX_RING_DIM).expect("decode overlay batch");
    assert_eq!(pb.layer, 7);
    assert_eq!(
        pb.ack_configure, None,
        "non-zero overlay layer must not carry main-pane ack_configure"
    );

    // 2. Per-layer queue isolation: layer 1 FULL_FRAME and overflow never wipe layer 0 deltas;
    //    OverlayRemoved { id: 1 } drops layer 1 batches while leaving layer 0 intact.
    let make_layer = |layer: u32, seq: u32, full: bool| PixelBatch {
        batch_seq: seq,
        surface_gen: 1,
        layer,
        width: 4,
        height: 4,
        scale_fp8: 256,
        format: PixelFormat::Bgra8,
        color_space: ColorSpace::Srgb,
        premultiplied: true,
        full_frame: full,
        ack_configure: (layer == 0).then_some(u64::from(seq)),
        rects: vec![PixelRectUpdate {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
            stride: 16,
            data: vec![seq as u8; 64],
        }],
    };
    let mut q = RemoteEventQueue::default();
    assert!(matches!(
        q.push_batch(make_layer(0, 1, false)),
        PushBatchOutcome::Queued
    ));
    assert!(matches!(
        q.push_batch(make_layer(1, 2, true)),
        PushBatchOutcome::Queued
    ));
    // Overflow layer 1 only (layer 1 already holds 1 FULL_FRAME batch from seq=2).
    for seq in 3u32..2 + (MAX_QUEUED_TILE_BATCHES as u32) {
        assert!(matches!(
            q.push_batch(make_layer(1, seq, false)),
            PushBatchOutcome::Queued
        ));
    }
    assert!(matches!(
        q.push_batch(make_layer(1, 50, false)),
        PushBatchOutcome::OverflowRequestFull
    ));
    // Layer 0 still accepts new patches cleanly!
    assert!(matches!(
        q.push_batch(make_layer(0, 51, false)),
        PushBatchOutcome::Queued
    ));
    // Removing overlay 1 purges pending layer 1 batches and keeps layer 0.
    q.push_event(RemoteStreamEvent::OverlayRemoved { id: 1 });
    let drained = q.drain();
    let layer0_seqs: Vec<u32> = drained
        .iter()
        .filter_map(|e| match e {
            RemoteStreamEvent::Batch(b) if b.layer == 0 => Some(b.batch_seq),
            _ => None,
        })
        .collect();
    assert_eq!(layer0_seqs, vec![1, 51]);
    assert!(
        !drained
            .iter()
            .any(|e| matches!(e, RemoteStreamEvent::Batch(b) if b.layer == 1)),
        "OverlayRemoved must purge queued layer 1 batches"
    );
}

#[test]
fn remote_v2_tile_batch_sender_multilayer_shares_seq_and_request_full_marks_all_layers() {
    let now = std::time::Instant::now();
    let mut sender = TileBatchSender::new(
        8,
        8,
        256,
        PixelFormat::Bgra8,
        ColorSpace::Srgb,
        true,
        4,
        120,
        now,
    );
    assert!(sender.layer_reconfigure(1, 4, 4, 256, PixelFormat::Bgra8, ColorSpace::Srgb, true));
    let main_fb = vec![0x11; 8 * 8 * 4];
    let ov_fb = vec![0x22; 4 * 4 * 4];

    let b0 = sender
        .emit_from_framebuffer(&main_fb, 8 * 4, now)
        .expect("emit main")
        .expect("main batch");
    assert_eq!((b0.layer, b0.batch_seq, b0.full_frame), (0, 1, true));

    let b1 = sender
        .emit_layer_from_framebuffer(1, &ov_fb, 4 * 4, now)
        .expect("emit layer 1")
        .expect("layer 1 batch");
    assert_eq!(
        (b1.layer, b1.batch_seq, b1.full_frame, b1.ack_configure),
        (1, 2, true, 0)
    );
    assert!(!sender.any_damage());

    // RequestFull must mark both main and overlay layers full.
    sender.handle_control(
        &RemotePacket::RequestFull {
            reason: "resync".to_owned(),
        },
        now,
    );
    assert!(!sender.damage().is_empty());
    assert!(sender.layer_has_damage(1));
    sender.layer_remove(1);
    assert!(!sender.layer_has_damage(1));
}

#[test]
fn overlay_remove_and_cap_return_purged_batch_seq_and_outbound_ack_stays_monotonic() {
    use crate::pane::MAX_OVERLAYS_PER_PANE;

    let make_layer = |layer: u32, seq: u32| PixelBatch {
        batch_seq: seq,
        surface_gen: 1,
        layer,
        width: 2,
        height: 2,
        scale_fp8: 256,
        format: PixelFormat::Bgra8,
        color_space: ColorSpace::Srgb,
        premultiplied: true,
        full_frame: true,
        ack_configure: None,
        rects: vec![PixelRectUpdate {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            stride: 8,
            data: vec![1; 16],
        }],
    };

    // 1. OverlayRemoved returns the highest purged batch_seq so the endpoint can ack it.
    let mut q = RemoteEventQueue::default();
    assert!(matches!(
        q.push_batch(make_layer(1, 12)),
        PushBatchOutcome::Queued
    ));
    assert_eq!(
        q.push_event(RemoteStreamEvent::OverlayRemoved { id: 1 }),
        Some(12)
    );

    // 2. Non-zero layers past MAX_OVERLAYS_PER_PANE are rejected with DroppedOverlayCap(seq).
    for id in 1..=(MAX_OVERLAYS_PER_PANE as u32) {
        assert!(matches!(
            q.push_batch(make_layer(id, 100 + id)),
            PushBatchOutcome::Queued
        ));
    }
    let over_id = (MAX_OVERLAYS_PER_PANE as u32) + 1;
    assert!(matches!(
        q.push_batch(make_layer(over_id, 200)),
        PushBatchOutcome::DroppedOverlayCap(200)
    ));

    // 3. OutboundState BatchAck advances monotonically (newer purge ack not overwritten by older).
    let ch = OutboundChannel::default();
    assert!(ch.push(RemotePacket::BatchAck {
        last_batch_seq: 12,
        window: None,
    }));
    assert!(ch.push(RemotePacket::BatchAck {
        last_batch_seq: 10,
        window: Some(3),
    }));
    assert_eq!(
        ch.try_pop(),
        Some(RemotePacket::BatchAck {
            last_batch_seq: 12,
            window: Some(3),
        })
    );
}
