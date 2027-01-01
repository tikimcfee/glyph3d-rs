//! Framed remote pixel stream wire protocol v2 (`TileBatch` / `DirtyTiles`) over Unix socket
//! (including an injected `data.sock` `UnixStream`) or loopback TCP.
//!
//! Packets are framed on the wire as `[len: u32 LE][kind: u8][body...]`, capped at
//! [`MAX_REMOTE_PACKET_BYTES`]:
//! - `kind = 0x01`: compact JSON control (`<= MAX_REMOTE_JSON_BYTES`, 64 KiB) carrying `Hello`,
//!   `Configure`, `BatchAck`, `Visibility`, `Focus`, `SetPace`, `RequestFull`, `Input`, `Ping`, `Pong`,
//!   `Close`.
//! - `kind = 0x02`: atomic binary [`TileBatch`] (32-byte header + `rect_count` × 16-byte rect
//!   header + payload), supporting `Raw`, `Rle4`, raw `Deflate` (level 1, zip-bomb guarded),
//!   and 4-byte `SOLID_FILL`.
//!
//! This crate stays strictly GPU-free, network-runtime-free, and `Bytes`-free (`docs/stage.md`).

mod client;
mod codec;
mod endpoint;
mod protocol;
mod queue;
mod sender;
mod transport;
mod wire;

#[cfg(test)]
mod tests_client;
#[cfg(test)]
mod tests_codec;
#[cfg(test)]
mod tests_endpoint;
#[cfg(test)]
mod tests_queues;
#[cfg(test)]
mod tests_sender;
#[cfg(test)]
mod tests_support;

pub use client::RemoteStreamClient;
pub(crate) use codec::full_frame_rects_cover_surface;
pub use codec::{
    decode_deflate, decode_rle4, decode_tile_batch, encode_deflate, encode_rle4, encode_tile_rect,
    full_frame_covers_surface,
};
pub use endpoint::RemoteStreamEndpoint;
pub use protocol::{
    FrameEncoding, RemotePacket, RemoteStreamEvent, TileBatch, TileRect,
    DEFAULT_INFLIGHT_WINDOW_DESKTOP, DEFAULT_INFLIGHT_WINDOW_EINK, DEFAULT_PACE_BURST,
    DEFAULT_PACE_HZ, DEFAULT_SCALE_FP8, FULL_FRAME_AREA_THRESHOLD_PCT, MAX_ACCUMULATED_DIRTY_RECTS,
    MAX_BATCH_RECTS, MAX_DECODED_FRAME_BYTES, MAX_PACE_HZ, MAX_QUEUED_TILE_BATCHES,
    MAX_QUEUED_TILE_BYTES_DESKTOP, MAX_QUEUED_TILE_BYTES_EDGE, MAX_REMOTE_JSON_BYTES,
    MAX_REMOTE_PACKET_BYTES, MAX_SCALE_FP8, MIN_PACE_HZ, MIN_SCALE_FP8, REMOTE_PROTOCOL_VERSION,
    TILE_BATCH_HEADER_BYTES, TILE_RECT_HEADER_BYTES,
};
pub use sender::{DirtyRect, DirtyRectAccumulator, PaceBucket, TileBatchSender};
pub use transport::validate_remote_addr;
pub use wire::{read_packet, try_read_packet_from_buf, write_packet};
