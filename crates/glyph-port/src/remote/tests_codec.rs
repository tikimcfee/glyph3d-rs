//! Wire framing, RLE4/Deflate/SOLID_FILL codec, zip-bomb guard, and `FULL_FRAME` coverage tests.

use std::io::{Cursor, Read, Write};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::{ColorSpace, ContentKind, Modifiers, PixelFormat, SurfaceInput, SurfaceMeta};

use super::protocol::WIRE_KIND_JSON;
use super::tests_support::sample_batch_raw;
use super::*;

/// Every packet carries a kind byte; a bare JSON body without one is refused.
#[test]
fn remote_packet_without_a_kind_byte_is_rejected() {
    let json = serde_json::to_vec(&RemotePacket::Close).expect("serialize");
    let mut raw = Vec::new();
    raw.extend_from_slice(&(json.len() as u32).to_le_bytes());
    raw.extend_from_slice(&json);
    let err = read_packet(&mut Cursor::new(raw)).expect_err("untagged JSON");
    assert!(err.contains("unknown remote wire packet kind"), "{err}");
}

#[test]
fn focus_packet_json_shape_is_the_externally_tagged_variant() {
    // The wire body other implementations (guests, producers in other languages) match on.
    let mut buf = Vec::new();
    write_packet(&mut buf, &RemotePacket::Focus { focused: false }).expect("write focus");
    assert_eq!(&buf[4..], b"\x01{\"Focus\":{\"focused\":false}}");
}

#[test]
fn rle4_roundtrip_empty_long_runs_and_mixed_pixels() {
    assert!(encode_rle4(&[]).is_empty());
    assert_eq!(decode_rle4(&[], 0).expect("empty decode"), Vec::<u8>::new());

    let mut pixels = Vec::new();
    for _ in 0..600 {
        pixels.extend_from_slice(&[10, 20, 30, 255]);
    }
    for i in 0u8..17 {
        pixels.extend_from_slice(&[i, i.wrapping_mul(3), 255 - i, 255]);
    }
    for _ in 0..42 {
        pixels.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    }

    let encoded = encode_rle4(&pixels);
    assert!(encoded.len() < pixels.len() / 5);
    let decoded = decode_rle4(&encoded, pixels.len()).expect("decode RLE4");
    assert_eq!(decoded, pixels);
}

#[test]
fn rle4_rejects_truncated_zero_count_and_oversized_corruption() {
    assert!(decode_rle4(&[1, 2, 3, 4], 4).is_err());
    assert!(decode_rle4(&[1, 2, 3, 4, 5, 6], 8).is_err());
    assert!(decode_rle4(&[0, 10, 20, 30, 40], 4).is_err());
    assert!(decode_rle4(&[10, 1, 2, 3, 4], 16).is_err());
    assert!(decode_rle4(&[2, 1, 2, 3, 4], 16).is_err());
    assert!(decode_rle4(&[1, 1, 2, 3, 4], 3).is_err());
    assert!(decode_rle4(&[], MAX_DECODED_FRAME_BYTES + 4).is_err());
}

/// Phase 2c Check (4) — `glyph-port` half:
/// Roundtrips `Raw`, `Rle4`, `Deflate`, and 4-byte `SOLID_FILL` through the v2 `TileBatch`
/// binary codec, and verifies zip-bomb, truncation, out-of-bounds rect, and oversized
/// rejection before allocation.
#[test]
fn tile_batch_codecs_roundtrip_and_reject_zip_bomb_and_out_of_bounds() {
    // 1. Raw, Rle4, Deflate, and SOLID_FILL all inside one atomic 4-rect TileBatch.
    let mut raw_px = Vec::new();
    for i in 0u32..16 {
        raw_px.extend_from_slice(&[(i * 17) as u8, (i * 31) as u8, (i * 53) as u8, 255]);
    }
    let rle_px = [0x11, 0x22, 0x33, 0xff].repeat(64);
    let mut deflate_px = Vec::with_capacity(16 * 16 * 4);
    for y in 0u8..16 {
        for x in 0u8..16 {
            // Repeating text-like anti-aliased horizontal pattern where Deflate shines.
            let v = if (x % 4) == 0 {
                240
            } else {
                (x * 13).wrapping_add(y)
            };
            deflate_px.extend_from_slice(&[v, v.wrapping_add(10), 200, 255]);
        }
    }
    let deflate_wire = encode_deflate(&deflate_px).expect("encode deflate");
    assert!(
        deflate_wire.len() < deflate_px.len(),
        "Deflate should compress structured UI pixels"
    );
    let solid_px = [0xaa, 0xbb, 0xcc, 0xff];

    let batch = TileBatch {
        batch_seq: 42,
        surface_gen: 7,
        layer: 0,
        ack_configure: 0x1_0000_0009, // > u32::MAX proves full u64 ack_configure preservation
        surface_w: 64,
        surface_h: 64,
        scale_fp8: 512,
        format: PixelFormat::Bgra8,
        color_space: ColorSpace::Srgb,
        full_frame: false,
        premultiplied: true,
        rects: vec![
            TileRect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
                codec: FrameEncoding::Raw,
                solid_fill: false,
                payload: raw_px.clone(),
            },
            TileRect {
                x: 8,
                y: 0,
                w: 8,
                h: 8,
                codec: FrameEncoding::Rle4,
                solid_fill: false,
                payload: encode_rle4(&rle_px),
            },
            TileRect {
                x: 0,
                y: 16,
                w: 16,
                h: 16,
                codec: FrameEncoding::Deflate,
                solid_fill: false,
                payload: deflate_wire,
            },
            TileRect {
                x: 32,
                y: 32,
                w: 16,
                h: 8,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: solid_px.to_vec(),
            },
        ],
    };

    let mut wire = Vec::new();
    write_packet(&mut wire, &RemotePacket::TileBatch(batch.clone())).expect("write TileBatch");
    let parsed = read_packet(&mut Cursor::new(&wire)).expect("read TileBatch");
    assert_eq!(parsed, RemotePacket::TileBatch(batch));

    let RemotePacket::TileBatch(parsed_batch) = parsed else {
        unreachable!()
    };
    let decoded = decode_tile_batch(parsed_batch, MAX_RING_DIM).expect("decode TileBatch");
    assert_eq!(decoded.batch_seq, 42);
    assert_eq!(decoded.surface_gen, 7);
    assert_eq!(decoded.ack_configure, Some(0x1_0000_0009));
    assert_eq!(decoded.scale_fp8, 512);
    assert!(decoded.premultiplied);
    assert!(!decoded.full_frame);
    assert_eq!(decoded.rects.len(), 4);
    assert_eq!(decoded.rects[0].data, raw_px);
    assert_eq!(decoded.rects[1].data, rle_px);
    assert_eq!(decoded.rects[2].data, deflate_px);
    assert_eq!(decoded.rects[3].data, solid_px.repeat(16 * 8));

    // 2. Deflate zip-bomb guard: a tiny compressed stream expanding to 1 MiB for a 4x4 (64 B)
    //    rect MUST be rejected immediately by `take(expected + 1)` without inflating 1 MiB.
    let bomb_raw = vec![0u8; 1024 * 1024];
    let mut bomb_enc = DeflateEncoder::new(Vec::new(), Compression::best());
    bomb_enc.write_all(&bomb_raw).expect("write bomb");
    let bomb_wire = bomb_enc.finish().expect("finish bomb");
    assert!(
        bomb_wire.len() < 4096,
        "bomb must be tiny on wire, got {} bytes",
        bomb_wire.len()
    );
    let bomb_err = decode_deflate(&bomb_wire, 64).expect_err("zip-bomb rejected");
    assert!(
        bomb_err.contains("zip-bomb") || bomb_err.contains("exceeds"),
        "{bomb_err}"
    );

    // Also rejected inside decode_tile_batch (all-or-nothing).
    let bomb_batch = TileBatch {
        batch_seq: 43,
        surface_gen: 7,
        layer: 0,
        ack_configure: 0,
        surface_w: 16,
        surface_h: 16,
        scale_fp8: 256,
        format: PixelFormat::Rgba8,
        color_space: ColorSpace::Srgb,
        full_frame: false,
        premultiplied: false,
        rects: vec![TileRect {
            x: 0,
            y: 0,
            w: 4,
            h: 4,
            codec: FrameEncoding::Deflate,
            solid_fill: false,
            payload: bomb_wire,
        }],
    };
    assert!(decode_tile_batch(bomb_batch, MAX_RING_DIM).is_err());

    // 3. Truncated Deflate stream rejected.
    let valid_def = encode_deflate(&[1, 2, 3, 4].repeat(64)).expect("deflate");
    assert!(decode_deflate(&valid_def[..valid_def.len() / 2], 64 * 4).is_err());
    // Short decoded output rejected (expected 64*4, gave 16*4).
    let short_def = encode_deflate(&[1, 2, 3, 4].repeat(16)).expect("deflate");
    assert!(decode_deflate(&short_def, 64 * 4).is_err());

    // 4. Out-of-bounds rect rejected on wire AND in decode_tile_batch.
    let oob_batch = TileBatch {
        batch_seq: 44,
        surface_gen: 1,
        layer: 0,
        ack_configure: 0,
        surface_w: 16,
        surface_h: 16,
        scale_fp8: 256,
        format: PixelFormat::Rgba8,
        color_space: ColorSpace::Srgb,
        full_frame: false,
        premultiplied: false,
        rects: vec![TileRect {
            x: 12,
            y: 0,
            w: 8, // 12 + 8 = 20 > 16!
            h: 4,
            codec: FrameEncoding::Raw,
            solid_fill: true,
            payload: vec![1, 2, 3, 4],
        }],
    };
    let mut oob_wire = Vec::new();
    write_packet(&mut oob_wire, &RemotePacket::TileBatch(oob_batch.clone())).expect("write");
    assert!(
        read_packet(&mut Cursor::new(&oob_wire)).is_err(),
        "read_packet must reject out-of-bounds rect"
    );
    assert!(
        decode_tile_batch(oob_batch, MAX_RING_DIM).is_err(),
        "decode_tile_batch must reject out-of-bounds rect"
    );

    // 5. SOLID_FILL with wrong payload length rejected.
    let bad_solid = TileBatch {
        batch_seq: 45,
        surface_gen: 1,
        layer: 0,
        ack_configure: 0,
        surface_w: 16,
        surface_h: 16,
        scale_fp8: 256,
        format: PixelFormat::Rgba8,
        color_space: ColorSpace::Srgb,
        full_frame: false,
        premultiplied: false,
        rects: vec![TileRect {
            x: 0,
            y: 0,
            w: 4,
            h: 4,
            codec: FrameEncoding::Raw,
            solid_fill: true,
            payload: vec![1, 2, 3], // != 4
        }],
    };
    assert!(write_packet(&mut Vec::new(), &RemotePacket::TileBatch(bad_solid.clone())).is_err());
    assert!(decode_tile_batch(bad_solid, MAX_RING_DIM).is_err());
}

#[test]
fn packet_codec_roundtrips_all_variants_and_rejects_oversized_packets() {
    let packets = vec![
        RemotePacket::Hello {
            version: REMOTE_PROTOCOL_VERSION,
            meta: SurfaceMeta {
                title: "Remote App".to_owned(),
                app_id: "rex.remote".to_owned(),
                kind: ContentKind::ExternalTexture,
                ..SurfaceMeta::default()
            },
            inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
            max_dim: MAX_RING_DIM,
        },
        RemotePacket::TileBatch(sample_batch_raw(1, 1, 4, 2, vec![42u8; 32], true)),
        RemotePacket::Configure {
            serial: 7,
            width: 1280,
            height: 720,
            scale_fp8: 512,
        },
        RemotePacket::BatchAck {
            last_batch_seq: 1,
            window: Some(DEFAULT_INFLIGHT_WINDOW_DESKTOP),
        },
        RemotePacket::BatchAck {
            last_batch_seq: 2,
            window: None,
        },
        RemotePacket::Visibility { visible: false },
        RemotePacket::Focus { focused: true },
        RemotePacket::SetPace { hz: 120 },
        RemotePacket::RequestFull {
            reason: "surface_gen_mismatch".to_owned(),
        },
        RemotePacket::Input {
            event: SurfaceInput::Key {
                key: "Enter".to_owned(),
                code: Some("Enter".to_owned()),
                text: Some("\r".to_owned()),
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        },
        RemotePacket::Ping { nonce: 0x1234 },
        RemotePacket::Pong { nonce: 0x1234 },
        RemotePacket::Close,
    ];

    let mut buf = Vec::new();
    for pkt in &packets {
        write_packet(&mut buf, pkt).expect("write packet");
    }
    let mut cursor = Cursor::new(buf);
    for expected in &packets {
        let decoded = read_packet(&mut cursor).expect("read packet");
        assert_eq!(&decoded, expected);
    }

    // Reject oversized length prefix immediately without OOM.
    let oversized_len = ((MAX_REMOTE_PACKET_BYTES as u32) + 1).to_le_bytes();
    assert!(read_packet(&mut Cursor::new(oversized_len)).is_err());

    // Reject zero-length packet.
    assert!(read_packet(&mut Cursor::new(0u32.to_le_bytes())).is_err());

    // Reject oversized packet on write_packet before emitting bytes.
    let huge_pkt = RemotePacket::TileBatch(TileBatch {
        batch_seq: 1,
        surface_gen: 1,
        layer: 0,
        ack_configure: 0,
        surface_w: 1,
        surface_h: 1,
        scale_fp8: 256,
        format: PixelFormat::Rgba8,
        color_space: ColorSpace::Srgb,
        full_frame: true,
        premultiplied: false,
        rects: vec![TileRect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            codec: FrameEncoding::Raw,
            solid_fill: false,
            payload: vec![0u8; MAX_REMOTE_PACKET_BYTES],
        }],
    });
    let mut sink = Vec::new();
    assert!(write_packet(&mut sink, &huge_pkt).is_err());
    assert!(sink.is_empty());
}

#[test]
fn remote_packet_rejects_oversized_json_and_json_encoded_tile_batch() {
    let mut raw = Vec::new();
    raw.extend_from_slice(&((MAX_REMOTE_JSON_BYTES as u32) + 1).to_le_bytes());
    raw.push(WIRE_KIND_JSON);
    assert!(read_packet(&mut Cursor::new(raw)).is_err());

    // JSON body trying to carry a TileBatch variant must be refused.
    let fake_json = br#"{"TileBatch":{}}"#;
    let mut framed = Vec::new();
    framed.extend_from_slice(&((1 + fake_json.len()) as u32).to_le_bytes());
    framed.push(WIRE_KIND_JSON);
    framed.extend_from_slice(fake_json);
    assert!(read_packet(&mut Cursor::new(framed)).is_err());
}

/// `I9` mutation-killing zip-bomb guard test: proves `decode_deflate` uses `take(expected + 1)`
/// and stops reading BEFORE decoding subsequent corrupt blocks past `expected + 1`.
#[test]
fn deflate_zip_bomb_take_guard_stops_before_reading_past_expected_plus_one() {
    // Two valid RFC 1951 §3.2.4 non-final stored blocks of 32 KiB each (64 KiB total, larger
    // than miniz_oxide's 32 KiB internal ring buffer), immediately followed by an illegal
    // reserved block header (BFINAL=1, BTYPE=11 -> 0x07).
    let block_len: u16 = 32 * 1024;
    let mut crafted = Vec::with_capacity(2 * (5 + usize::from(block_len)) + 1);
    for _ in 0..2 {
        crafted.push(0x00); // BFINAL=0, BTYPE=00 (stored)
        crafted.extend_from_slice(&block_len.to_le_bytes());
        crafted.extend_from_slice(&(!block_len).to_le_bytes());
        crafted.extend_from_slice(&vec![0u8; usize::from(block_len)]);
    }
    crafted.push(0x07); // illegal reserved BTYPE=11

    // Counterfactual check: an unbounded DeflateDecoder reaches 0x07 and fails with I/O error.
    let mut raw_dec = DeflateDecoder::new(&crafted[..]);
    assert!(
        raw_dec.read_to_end(&mut Vec::new()).is_err(),
        "unbounded inflate must hit trailing illegal block 0x07"
    );

    // With `take(64 + 1)`, decode_deflate stops after reading 65 bytes of Block 1 and rejects
    // as zip-bomb WITHOUT ever reaching the illegal 0x07 byte! Removing `.take(expected + 1)`
    // reads past 64 KiB into 0x07 and fails with "invalid raw Deflate stream" instead.
    let err = decode_deflate(&crafted, 64).expect_err("must reject as zip-bomb");
    assert!(
        err.contains("zip-bomb"),
        "take(expected+1) guard must stop before corrupt trailing block, got: {err}"
    );
}

/// Minor regression tests: partial-only `FULL_FRAME` is rejected while multi-rect full covers
/// pass, and peer `scale_fp8` is clamped into `MIN_SCALE_FP8..=MAX_SCALE_FP8` (`64..=4096`).
#[test]
fn partial_full_frame_rejected_and_peer_scale_fp8_clamped() {
    // Partial-only FULL_FRAME (only covers top-left 4x4 of an 8x8 surface) MUST be rejected.
    let partial_full = TileBatch {
        batch_seq: 1,
        surface_gen: 1,
        layer: 0,
        ack_configure: 0,
        surface_w: 8,
        surface_h: 8,
        scale_fp8: 256,
        format: PixelFormat::Bgra8,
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
            payload: vec![1, 2, 3, 255],
        }],
    };
    let err = decode_tile_batch(partial_full, MAX_RING_DIM).expect_err("partial FULL_FRAME");
    assert!(err.contains("do not cover full surface"), "{err}");

    // Two overlapping half-rects that miss the right half despite area == W*H MUST fail!
    assert!(!full_frame_covers_surface(
        8,
        8,
        &[(0, 0, 4, 8), (0, 0, 4, 8)]
    ));
    // Four exact quadrants covering 8x8 MUST pass!
    assert!(full_frame_covers_surface(
        8,
        8,
        &[(0, 0, 4, 4), (4, 0, 4, 4), (0, 4, 4, 4), (4, 4, 4, 4)]
    ));

    // Peer scale_fp8 below MIN_SCALE_FP8 (1) clamps to 64; above MAX_SCALE_FP8 clamps to 4096.
    let tiny_scale = decode_tile_batch(
        TileBatch {
            scale_fp8: 1,
            ..sample_batch_raw(1, 1, 2, 2, vec![0; 16], true)
        },
        MAX_RING_DIM,
    )
    .expect("tiny scale clamped");
    assert_eq!(tiny_scale.scale_fp8, MIN_SCALE_FP8);

    let huge_scale = decode_tile_batch(
        TileBatch {
            scale_fp8: u16::MAX,
            ..sample_batch_raw(2, 1, 2, 2, vec![0; 16], true)
        },
        MAX_RING_DIM,
    )
    .expect("huge scale clamped");
    assert_eq!(huge_scale.scale_fp8, MAX_SCALE_FP8);
}
