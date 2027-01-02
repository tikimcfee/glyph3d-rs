//! Shared test helpers for `remote` unit tests.

use std::sync::Arc;
use std::time::Duration;

use crate::surface::{ColorSpace, PixelFormat};

use super::{
    FrameEncoding, RemoteStreamClient, RemoteStreamEvent, TileBatch, TileRect, DEFAULT_SCALE_FP8,
};

/// Connect in the background and wait for the `Connected` event.
pub(super) fn connect_ready(addr: &str, wake: Arc<dyn Fn() + Send + Sync>) -> RemoteStreamClient {
    let client = RemoteStreamClient::connect_background(addr, wake).expect("connect");
    match client.recv_event_timeout(Duration::from_secs(2)) {
        Some(RemoteStreamEvent::Connected) => client,
        other => panic!("expected Connected, got {other:?}"),
    }
}

pub(super) fn sample_batch_raw(
    batch_seq: u32,
    surface_gen: u32,
    w: u16,
    h: u16,
    pixels: Vec<u8>,
    full_frame: bool,
) -> TileBatch {
    TileBatch {
        batch_seq,
        surface_gen,
        layer: 0,
        ack_configure: 0,
        surface_w: w,
        surface_h: h,
        scale_fp8: DEFAULT_SCALE_FP8,
        format: PixelFormat::Rgba8,
        color_space: ColorSpace::Srgb,
        full_frame,
        premultiplied: false,
        rects: vec![TileRect {
            x: 0,
            y: 0,
            w,
            h,
            codec: FrameEncoding::Raw,
            solid_fill: false,
            payload: pixels,
        }],
    }
}
