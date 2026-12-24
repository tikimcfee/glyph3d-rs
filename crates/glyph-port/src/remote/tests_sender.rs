//! Sender-side dirty-region coalescing, pacing, visibility gating, and sliding-window tests.

use std::io::Cursor;
use std::time::{Duration, Instant};

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::{ColorSpace, PixelFormat};

use super::queue::{PushBatchOutcome, RemoteEventQueue};
use super::*;

/// Phase 2c Check (1) — RFB dirty-region union under sliding-window backpressure (`I11`):
/// 50 disjoint updates while `in_flight == inflight_window` coalesce into ONE complete
/// `TileBatch` on `BatchAck` with current pixel values, `0` lost rects, and `0` bytes at idle.
#[test]
fn fifty_disjoint_updates_while_window_full_coalesce_into_one_complete_batch() {
    let t0 = Instant::now();
    let w: u16 = 640;
    let h: u16 = 480;
    let stride = usize::from(w) * 4;
    let mut fb = vec![0u8; stride * usize::from(h)];

    // Desktop window W = 2..3; E-Ink window W = 1 tested here.
    let mut sender = TileBatchSender::new(
        w,
        h,
        DEFAULT_SCALE_FP8,
        PixelFormat::Bgra8,
        ColorSpace::Srgb,
        true,
        1, // W = 1 so initial FULL_FRAME fills the sliding window -> available_window == 0
        DEFAULT_PACE_HZ,
        t0,
    );
    // Emit initial FULL_FRAME (in_flight: 0 -> 1 == W).
    let init = sender
        .emit_from_framebuffer(&fb, stride, t0)
        .expect("emit init")
        .expect("initial full frame");
    assert!(init.full_frame);
    assert_eq!(sender.available_window(), 0);
    assert_eq!(sender.in_flight(), 1);

    // Apply 50 strictly disjoint 8x8 updates on a 10x5 grid (spaced by 32px so non-adjacent)
    // while sliding window is full.
    let mut expected_rects = Vec::new();
    for idx in 0u16..50 {
        let col = idx % 10;
        let row = idx / 10;
        let rx = col * 48 + 4;
        let ry = row * 48 + 4;
        let rw = 8u16;
        let rh = 8u16;
        let color = [
            (idx * 5 + 1) as u8,
            (idx * 9 + 2) as u8,
            (idx * 13 + 3) as u8,
            255,
        ];
        for py in ry..ry + rh {
            for px in rx..rx + rw {
                let off = usize::from(py) * stride + usize::from(px) * 4;
                fb[off..off + 4].copy_from_slice(&color);
            }
        }
        let r = DirtyRect::new(rx, ry, rw, rh);
        sender.mark_dirty(r);
        expected_rects.push((r, color));

        // While window is full, sender MUST emit 0 bytes (zero lost rects, zero pixel copies).
        assert!(
            sender
                .emit_from_framebuffer(&fb, stride, t0)
                .expect("emit blocked")
                .is_none(),
            "must emit 0 batches while sliding window is full"
        );
    }
    assert_eq!(sender.damage().rect_count(), 50);
    assert!(!sender.damage().is_full_frame());

    // Overwrite rect #0 with a newer pixel value before BatchAck arrives: the coalesced batch
    // must snapshot the CURRENT framebuffer pixels (never stale old pixels).
    let new_color_0 = [0xfe, 0xdc, 0xba, 0xff];
    let r0 = expected_rects[0].0;
    for py in r0.y..r0.y + r0.h {
        for px in r0.x..r0.x + r0.w {
            let off = usize::from(py) * stride + usize::from(px) * 4;
            fb[off..off + 4].copy_from_slice(&new_color_0);
        }
    }
    expected_rects[0].1 = new_color_0;
    sender.mark_dirty(r0);
    assert_eq!(
        sender.damage().rect_count(),
        50,
        "re-dirtying rect #0 must coalesce in place without adding a 51st rect"
    );

    // BatchAck arrives -> emits ONE complete TileBatch carrying all 50 disjoint rects!
    let t1 = t0 + Duration::from_millis(20);
    sender.handle_control(
        &RemotePacket::BatchAck {
            last_batch_seq: init.batch_seq,
            window: None,
        },
        t1,
    );
    let coalesced = sender
        .emit_from_framebuffer(&fb, stride, t1)
        .expect("emit coalesced")
        .expect("one coalesced batch");
    assert!(!coalesced.full_frame);
    assert_eq!(coalesced.rects.len(), 50);

    // Decode over the wire and apply onto a shadow framebuffer to prove ZERO lost rects.
    let mut wire = Vec::new();
    write_packet(&mut wire, &RemotePacket::TileBatch(coalesced)).expect("write");
    let RemotePacket::TileBatch(wire_batch) = read_packet(&mut Cursor::new(&wire)).expect("read")
    else {
        panic!("expected TileBatch");
    };
    let decoded = decode_tile_batch(wire_batch, MAX_RING_DIM).expect("decode");
    let mut shadow = vec![0u8; stride * usize::from(h)];
    for rect in &decoded.rects {
        for row in 0..rect.height {
            let dst_y = (rect.y + row) as usize;
            let dst_off = dst_y * stride + (rect.x as usize) * 4;
            let src_off = (row as usize) * (rect.stride as usize);
            let row_len = (rect.width as usize) * 4;
            shadow[dst_off..dst_off + row_len]
                .copy_from_slice(&rect.data[src_off..src_off + row_len]);
        }
    }
    assert_eq!(
        shadow, fb,
        "all 50 disjoint rects must arrive intact with current pixels"
    );

    // At idle (even with open window and advancing time), sender emits 0 bytes!
    let t2 = t1 + Duration::from_secs(1);
    sender.handle_control(
        &RemotePacket::BatchAck {
            last_batch_seq: decoded.batch_seq,
            window: None,
        },
        t2,
    );
    assert!(
        sender
            .emit_from_framebuffer(&fb, stride, t2)
            .expect("idle emit")
            .is_none(),
        "0 bps idle must emit zero batches"
    );
}

#[test]
fn dirty_accumulator_collapses_over_60_percent_area_or_over_64_rects_to_full_frame() {
    // > 60% area collapse (e.g. 61% of 100x100 = 6100 px)
    let mut acc = DirtyRectAccumulator::new(100, 100);
    acc.push(DirtyRect::new(0, 0, 100, 60)); // exactly 60% -> stays patch
    assert!(!acc.is_full_frame());
    assert_eq!(acc.rect_count(), 1);
    acc.push(DirtyRect::new(0, 62, 100, 1)); // now 61% -> collapses to FULL_FRAME
    assert!(acc.is_full_frame());
    let (full, rects) = acc.take().expect("full");
    assert!(full);
    assert_eq!(rects, vec![DirtyRect::new(0, 0, 100, 100)]);

    // > 64 disjoint rects collapse
    let mut acc2 = DirtyRectAccumulator::new(1000, 1000);
    for i in 0u16..64 {
        let x = (i % 16) * 10;
        let y = (i / 16) * 10;
        acc2.push(DirtyRect::new(x, y, 2, 2));
    }
    assert!(!acc2.is_full_frame());
    assert_eq!(acc2.rect_count(), 64);
    // 65th disjoint rect collapses to 1 FULL_FRAME rect.
    acc2.push(DirtyRect::new(500, 500, 2, 2));
    assert!(acc2.is_full_frame());
    let (full, rects) = acc2.take().expect("full");
    assert!(full);
    assert_eq!(rects, vec![DirtyRect::new(0, 0, 1000, 1000)]);
}

#[test]
fn pace_bucket_leading_edge_and_visibility_zero_bps() {
    let t0 = Instant::now();
    let mut bucket = PaceBucket::new(60, t0);
    // Leading edge: burst 2.0 fires immediately at t0 without waiting!
    assert!(bucket.try_consume(t0));
    assert!(bucket.try_consume(t0));
    assert!(!bucket.try_consume(t0));
    assert!(bucket.time_until_token(t0).unwrap() > Duration::ZERO);
    // After 1/60s (~17ms), 1 token refilled.
    let t1 = t0 + Duration::from_millis(17);
    assert!(bucket.try_consume(t1));
    assert!(!bucket.try_consume(t1));
    // 0 Hz pauses completely.
    bucket.set_hz(0, t1);
    assert!(!bucket.has_token(t1 + Duration::from_secs(10)));
    assert_eq!(bucket.time_until_token(t1 + Duration::from_secs(10)), None);

    // Visibility(false) pauses sender at 0 bps; Visibility(true) resets window + FULL_FRAME.
    let fb = vec![7u8; 16 * 16 * 4];
    let mut sender = TileBatchSender::new(
        16,
        16,
        256,
        PixelFormat::Rgba8,
        ColorSpace::Srgb,
        false,
        DEFAULT_INFLIGHT_WINDOW_DESKTOP,
        60,
        t0,
    );
    sender.handle_control(&RemotePacket::Visibility { visible: false }, t0);
    sender.mark_dirty(DirtyRect::new(0, 0, 4, 4));
    assert!(sender
        .emit_from_framebuffer(&fb, 16 * 4, t0)
        .unwrap()
        .is_none());
    sender.handle_control(&RemotePacket::Visibility { visible: true }, t1);
    assert_eq!(sender.available_window(), DEFAULT_INFLIGHT_WINDOW_DESKTOP);
    let reveal = sender
        .emit_from_framebuffer(&fb, 16 * 4, t1)
        .unwrap()
        .expect("reveal full frame");
    assert!(reveal.full_frame);
}

/// `I1` regression test: queuing patch P1 then FULL_FRAME F2 under `W = 3` (where F2
/// supersedes P1 so receiver only sends `BatchAck(F2)`) MUST return the full sliding window
/// `W = 3` cleanly with zero leak, ignore stale acks after `RequestFull`, and wrap cleanly
/// across `u32::MAX -> 0 -> 1`.
#[test]
fn full_frame_supersede_returns_full_window_and_ignores_stale_acks_across_wrap() {
    let t0 = Instant::now();
    let w = 16u16;
    let h = 16u16;
    let stride = usize::from(w) * 4;
    let fb = vec![0x55u8; stride * usize::from(h)];
    let mut sender = TileBatchSender::new(
        w,
        h,
        DEFAULT_SCALE_FP8,
        PixelFormat::Bgra8,
        ColorSpace::Srgb,
        true,
        DEFAULT_INFLIGHT_WINDOW_DESKTOP, // W = 3
        1000,
        t0,
    );
    let mut t = t0;
    // Emit initial FULL_FRAME (seq 1) and ack it.
    let init = sender
        .emit_from_framebuffer(&fb, stride, t)
        .unwrap()
        .unwrap();
    sender.handle_control(
        &RemotePacket::BatchAck {
            last_batch_seq: init.batch_seq,
            window: None,
        },
        t,
    );
    assert_eq!(sender.available_window(), 3);

    // Repeat 10 cycles of (P1 then F2) where receiver supersedes P1 with F2 and emits only
    // one BatchAck(F2): available_window MUST ALWAYS return to W = 3!
    let mut queue = RemoteEventQueue::default();
    for _ in 0..10 {
        t += Duration::from_millis(5);
        sender.mark_dirty(DirtyRect::new(0, 0, 4, 4));
        let p1 = sender
            .emit_from_framebuffer(&fb, stride, t)
            .unwrap()
            .expect("P1");
        assert!(!p1.full_frame);
        assert_eq!(sender.available_window(), 2);

        t += Duration::from_millis(5);
        sender.mark_full();
        let f2 = sender
            .emit_from_framebuffer(&fb, stride, t)
            .unwrap()
            .expect("F2");
        assert!(f2.full_frame);
        assert_eq!(sender.available_window(), 1);

        // Receiver queues P1 then F2: F2 supersedes P1, so receiver uploads ONLY F2 and sends
        // a single BatchAck { last_batch_seq: f2.batch_seq }.
        assert!(matches!(
            queue.push_batch(decode_tile_batch(p1, MAX_RING_DIM).unwrap()),
            PushBatchOutcome::Queued
        ));
        assert!(matches!(
            queue.push_batch(decode_tile_batch(f2.clone(), MAX_RING_DIM).unwrap()),
            PushBatchOutcome::Queued
        ));
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        sender.handle_control(
            &RemotePacket::BatchAck {
                last_batch_seq: f2.batch_seq,
                window: None,
            },
            t,
        );
        assert_eq!(
            sender.available_window(),
            3,
            "FULL_FRAME supersede must reclaim all W=3 slots cleanly"
        );
        assert_eq!(sender.in_flight(), 0);
    }

    // RequestFull while batches are in flight: stale BatchAck for pre-recovery seq MUST NOT
    // over-commit window!
    t += Duration::from_millis(5);
    sender.mark_dirty(DirtyRect::new(0, 0, 4, 4));
    let pre = sender
        .emit_from_framebuffer(&fb, stride, t)
        .unwrap()
        .unwrap();
    let pre_seq = pre.batch_seq;
    sender.handle_control(
        &RemotePacket::RequestFull {
            reason: "test".to_owned(),
        },
        t,
    );
    assert_eq!(sender.available_window(), 3);
    t += Duration::from_millis(5);
    let rec = sender
        .emit_from_framebuffer(&fb, stride, t)
        .unwrap()
        .unwrap();
    assert!(rec.full_frame);
    assert_eq!(sender.in_flight(), 1);
    assert_eq!(sender.available_window(), 2);
    // Late ack for pre_seq arrives -> MUST be ignored!
    sender.handle_control(
        &RemotePacket::BatchAck {
            last_batch_seq: pre_seq,
            window: None,
        },
        t,
    );
    assert_eq!(sender.in_flight(), 1);
    assert_eq!(sender.available_window(), 2);

    // Wrap-safe u32::MAX -> 0 -> 1 accounting.
    sender.set_seq_for_test(u32::MAX, u32::MAX);
    t += Duration::from_millis(5);
    sender.mark_dirty(DirtyRect::new(0, 0, 4, 4));
    let b0 = sender
        .emit_from_framebuffer(&fb, stride, t)
        .unwrap()
        .unwrap();
    assert_eq!(b0.batch_seq, 0);
    assert_eq!(sender.in_flight(), 1);
    t += Duration::from_millis(5);
    sender.mark_full();
    let b1 = sender
        .emit_from_framebuffer(&fb, stride, t)
        .unwrap()
        .unwrap();
    assert_eq!(b1.batch_seq, 1);
    assert_eq!(sender.in_flight(), 2);
    sender.handle_control(
        &RemotePacket::BatchAck {
            last_batch_seq: 1,
            window: None,
        },
        t,
    );
    assert_eq!(sender.in_flight(), 0);
    assert_eq!(sender.available_window(), 3);
}
