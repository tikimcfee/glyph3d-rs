//! `glyph-port` — versioned SurfacePort & ControlPort protocol contracts.
//!
//! Decouples `glyph-wm` and `glyph-compose` from any concrete content producer (terminals,
//! `glyph-engine` 3D scenes, future `frame_ring` / Wayland / remote TTY / `rex` streams).

pub mod control;
pub mod surface;

pub use control::{
    decode_request, decode_response, encode_line, ControlCommand, ControlRequest, ControlResponse,
    WmEvent, CONTROL_VERSION,
};
pub use surface::{
    CompositorMessage, ContentKind, ExternalTextureDesc, Modifiers, MouseButton, SurfaceInput,
    SurfaceMessage, SurfaceMeta, SurfaceProvider, PROTOCOL_VERSION,
};
