//! `glyph-port` — versioned SurfacePort & ControlPort protocol contracts.
//!
//! Decouples `glyph-wm` and `glyph-compose` from what fills a window: terminals, `glyph-engine`
//! 3D scenes, nested Wayland apps, `FrameRing` producers and the remote pixel stream
//! ([`remote`]). The `stagectl` binary speaks [`control`]. Guide: `docs/stage.md`.

#[cfg(unix)]
pub mod client;
pub mod control;
pub mod frame_ring;
pub mod gpu_handle;
pub mod input;
pub mod pane;
pub mod remote;
pub mod surface;

pub use control::{
    decode_request, decode_response, encode_line, render_stagectl_verbs_markdown, ContentZoomOp,
    ContentZoomTarget, ControlCommand, ControlRequest, ControlResponse, DebugOverlayFlags,
    DebugOverlayPatch, ShaderSource, SplitDir, StageDiagnosticEvent, StageShaderKind,
    StagectlVerbSpec, WmEvent, CONTROL_VERSION, STAGECTL_VERBS,
};
pub use frame_ring::{
    default_control_socket, ExternalSurfaceEvent, RingSlotState, SurfacePortRequest,
    SurfacePortResponse, SurfacePortServer, MAX_RING_DIM, RING_SLOTS,
};
pub use gpu_handle::{
    drm_format_is_opaque, GpuSurfaceHandle, DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888,
    DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
};
pub use input::{
    InputAt, InputButton, InputEvent, KeyAction, ScrollUnit, INPUT_INJECTION_FLAG, INPUT_MOD_ALT,
    INPUT_MOD_CTRL, INPUT_MOD_SHIFT, INPUT_MOD_SUPER, MAX_INPUT_CLICK_COUNT, MAX_INPUT_TEXT_BYTES,
};
pub use pane::{
    truncate_utf8_bytes, validate_src_crop, CursorImage, CursorShape, OverlayPlacement, PaneCursor,
    MAX_CURSOR_DIM, MAX_CURSOR_RGBA_BYTES, MAX_INLINE_CLIPBOARD_BYTES, MAX_OVERLAYS_PER_PANE,
    MAX_OVERLAY_COORD, MAX_WIRE_CURSOR_DIM, MAX_WIRE_CURSOR_RGBA_BYTES,
};
pub use remote::{
    full_frame_covers_surface, DirtyRect, DirtyRectAccumulator, FrameEncoding, PaceBucket,
    RemotePacket, TileBatch, TileBatchSender, TileRect, DEFAULT_INFLIGHT_WINDOW_DESKTOP,
    DEFAULT_INFLIGHT_WINDOW_EINK, DEFAULT_SCALE_FP8, MAX_BATCH_RECTS, MAX_REMOTE_PACKET_BYTES,
    MAX_SCALE_FP8, MIN_SCALE_FP8, REMOTE_PROTOCOL_VERSION,
};
pub use surface::{
    ColorSpace, CompositorMessage, ContentKind, ExternalTextureDesc, Modifiers, MouseButton,
    PixelBatch, PixelFormat, PixelFrame, PixelRectUpdate, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider, PROTOCOL_VERSION,
};
