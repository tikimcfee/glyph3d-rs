//! `glyph-port` — versioned SurfacePort & ControlPort protocol contracts.
//!
//! Decouples `glyph-wm` and `glyph-compose` from any concrete content producer (terminals,
//! `glyph-engine` 3D scenes, future `frame_ring` / Wayland / remote TTY / `rex` streams).

pub mod control;
pub mod frame_ring;
pub mod remote;
pub mod surface;

pub use control::{
    decode_request, decode_response, encode_line, ControlCommand, ControlRequest, ControlResponse,
    WmEvent, CONTROL_VERSION,
};
pub use frame_ring::{
    ExternalSurfaceEvent, RingSlotState, SurfacePortRequest, SurfacePortResponse,
    SurfacePortServer, MAX_RING_DIM, RING_SLOTS,
};
pub use remote::{FrameEncoding, RemotePacket, MAX_REMOTE_PACKET_BYTES, REMOTE_PROTOCOL_VERSION};
pub use surface::{
    CompositorMessage, ContentKind, ExternalTextureDesc, Modifiers, MouseButton, PixelFormat,
    PixelFrame, SurfaceInput, SurfaceMessage, SurfaceMeta, SurfaceProvider, PROTOCOL_VERSION,
};
