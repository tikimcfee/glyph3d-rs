//! Stage media surface integration: re-exports UI-free [`glyph_media`] codecs/wire protocol and
//! adds `wgpu`-backed GPU fence retirement ([`fence`]) and [`RemoteMediaProvider`] ([`provider`]).

pub mod audio_client;
pub mod disconnected_ui;
pub mod fence;
pub mod provider;

pub use audio_client::DeskAudioClient;
pub use fence::{GpuFenceRetirer, GpuFenceToken, RetiredGpuReleases};
pub use glyph_media::*;
pub use provider::{RemoteCursorShape, RemoteMediaAction, RemoteMediaProvider};

/// Map a [`MediaColorInfo`] wire tag to Stage's 2-plane NV12 shader color range.
#[must_use]
pub const fn nv12_color_range(color_info: MediaColorInfo) -> glyph_compose::Nv12ColorRange {
    if color_info.is_full_range() {
        glyph_compose::Nv12ColorRange::Full
    } else {
        glyph_compose::Nv12ColorRange::Limited
    }
}
