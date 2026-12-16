//! `glyph-port` — versioned SurfacePort & ControlPort protocol contracts.
//!
//! Decouples `glyph-wm` and `glyph-compose` from what fills a window: terminals, `glyph-engine`
//! 3D scenes, nested Wayland apps, `FrameRing` producers and the remote pixel stream
//! ([`remote`]). The `stagectl` binary speaks [`control`]. Guide: `docs/stage.md`.

pub mod control;
pub mod frame_ring;
pub mod gpu_handle;
pub mod remote;
pub mod surface;

pub use control::{
    decode_request, decode_response, encode_line, render_stagectl_verbs_markdown, ControlCommand,
    ControlRequest, ControlResponse, DebugOverlayFlags, DebugOverlayPatch, ShaderSource, SplitDir,
    StageDiagnosticEvent, StageShaderKind, StagectlVerbSpec, WmEvent, CONTROL_VERSION,
    STAGECTL_VERBS,
};
pub use frame_ring::{
    default_control_socket, ExternalSurfaceEvent, RingSlotState, SurfacePortRequest,
    SurfacePortResponse, SurfacePortServer, MAX_RING_DIM, RING_SLOTS,
};
pub use gpu_handle::{
    drm_format_is_opaque, GpuSurfaceHandle, DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888,
    DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
};
pub use remote::{FrameEncoding, RemotePacket, MAX_REMOTE_PACKET_BYTES, REMOTE_PROTOCOL_VERSION};
pub use surface::{
    CompositorMessage, ContentKind, ExternalTextureDesc, Modifiers, MouseButton, PixelFormat,
    PixelFrame, SurfaceInput, SurfaceMessage, SurfaceMeta, SurfaceProvider, PROTOCOL_VERSION,
};
