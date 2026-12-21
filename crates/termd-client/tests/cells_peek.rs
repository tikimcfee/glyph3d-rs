//! `termd_client::cells_payload_is_full` and `termd_client::cells_payload_is_view` read one
//! field of the `CELLS` header by its offset. This holds that offset to the wire crate's own
//! decoder, over generated frames of every flag combination, so a layout change in a `g3d-wire`
//! bump cannot leave the peek reading something else.

#[path = "support/cells_gen.rs"]
mod cells_gen;

use cells_gen::{gen_frame, Rng};
use termd_client::cells::{
    cells_flags, decode_cells, encode_cells, encode_cells_payload, CellsHeader, WireCursorShape,
};
use termd_client::frame::HEADER_LEN;
use termd_client::{cells_payload_is_full, cells_payload_is_view};

#[test]
fn the_peek_agrees_with_the_decoder_on_whole_screens_deltas_and_views() {
    let mut rng = Rng::new(0x5eed_f011);
    let (mut fulls, mut deltas, mut views) = (0u32, 0u32, 0u32);
    for i in 0..400u64 {
        let full = i % 3 == 0;
        let cols = rng.range(1, 60) as u16;
        let rows = rng.range(1, 30) as u16;
        // A whole screen restarts the frame chain at 1.
        let frame_id = if full { 1 } else { i + 2 };
        let mut frame = gen_frame(&mut rng, cols, rows, full, frame_id, i + 1);
        if full && i % 6 == 0 {
            frame.header.flags |= cells_flags::VIEW;
            frame.header.cursor_col = 0;
            frame.header.cursor_row = 0;
            frame.header.cursor_flags =
                CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
        }
        let payload = encode_cells_payload(&frame).expect("a generated frame encodes");
        let decoded = decode_cells(&payload).expect("and decodes");
        assert_eq!(
            cells_payload_is_full(&payload),
            decoded.header.is_full(),
            "frame {i}: flags {:#x}",
            decoded.header.flags
        );
        assert_eq!(
            cells_payload_is_view(&payload),
            decoded.header.is_view(),
            "frame {i}: flags {:#x}",
            decoded.header.flags
        );
        if decoded.header.is_full() {
            fulls += 1;
        } else {
            deltas += 1;
        }
        if decoded.header.is_view() {
            views += 1;
        }
        // The payload is what follows the frame header on the socket.
        let framed = encode_cells(7, &frame).unwrap();
        assert_eq!(&framed[HEADER_LEN..], payload.as_slice());
    }
    assert!(
        fulls >= 100 && deltas >= 200 && views >= 60,
        "compared {fulls} whole screens, {deltas} deltas, {views} views"
    );
}

#[test]
fn a_payload_too_short_for_the_flags_is_not_a_whole_screen_or_view() {
    let mut rng = Rng::new(1);
    let mut frame = gen_frame(&mut rng, 8, 4, true, 1, 1);
    frame.header.flags |= cells_flags::VIEW;
    frame.header.cursor_col = 0;
    frame.header.cursor_row = 0;
    frame.header.cursor_flags =
        CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
    let payload = encode_cells_payload(&frame).unwrap();
    assert!(cells_payload_is_full(&payload));
    assert!(cells_payload_is_view(&payload));
    for len in 0..24 {
        assert!(!cells_payload_is_full(&payload[..len]), "{len} bytes");
        assert!(!cells_payload_is_view(&payload[..len]), "{len} bytes");
    }
    assert!(cells_payload_is_full(&payload[..24]));
    assert!(cells_payload_is_view(&payload[..24]));
}
