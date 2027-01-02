//! Cross-platform out-of-process `SurfacePort` using a lock-free 3-slot SHM ring
//! (`FREE / WRITING / READY / HELD`) + Unix-socket control channel.
//!
//! Producers allocate a private `0o600` ring file via [`FrameRingWriter`] (or the high-level
//! [`SurfacePortClient`]) and signal frame availability over a newline-delimited JSON
//! Unix socket hosted by [`SurfacePortServer`]. The 128-byte header carries immutable
//! geometry (`0..32`) and an atomic-only `RingControl` block (`32..80`), while pixel slots
//! are transferred via `pread`/`pwrite` and header loads are protected by a chaining `SIGBUS`
//! guard so a truncated or hostile ring file can never crash or trigger UB in the compositor.

mod client;
mod protocol;
mod ring;
mod server;
mod shm;

#[cfg(test)]
mod gpu_frame_tests;
#[cfg(test)]
mod surface_port_teardown_tests;
#[cfg(test)]
mod tests;

pub use client::{SurfacePortClient, SurfacePortConnectOptions};
pub use protocol::{
    ExternalSurfaceEvent, SurfacePortRequest, SurfacePortResponse, MAX_CONCURRENT_PRODUCERS,
    MAX_SURFACE_PORT_LINE_BYTES,
};
pub use ring::{FrameRingReader, FrameRingWriter};
pub use server::SurfacePortServer;
pub use shm::{
    default_control_socket, private_runtime_dir, RingSlotState, MAX_RING_DIM, RING_HEADER_BYTES,
    RING_MAGIC, RING_SLOTS, RING_VERSION,
};
