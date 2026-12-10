//! The terminal wall cell renderer: CPU geometry, metrics, chrome, labels,
//! shapes, paper, replay, startup helpers, and (behind the `wgpu` feature) the
//! GPU pipelines, glyph/emoji source, offscreen capture, and golden renderer.
//!
//! Pure CPU modules compile under `--no-default-features` with no `wgpu`,
//! `winit`, or `egui` dependency.

pub mod camera;
pub mod cell;
pub mod chrome;
pub mod describe;
pub mod glyph_assets;
pub mod glyphs;
pub mod golden;
pub mod labels;
pub mod locate;
pub mod metrics;
pub mod paper;
#[cfg(feature = "wgpu")]
pub mod renderer;
pub mod replay;
pub mod shapes;
pub mod startup;
pub mod style;
pub mod test_pattern;

pub use camera::WallCamera;
pub use cell::{
    apply_hover_link_to_cell, apply_selection_to_cell, dirty_row_ranges,
    dirty_row_ranges_with_overlays, dirty_row_ranges_with_selection, pack_cell, pack_cell_resolved,
    pack_cell_style, resolve_cell_glyph, resolve_str_glyphs, snap_row_span_to_wide, CellGpu,
    CellLinkHover, CellSelection,
};
pub use glyph_assets::{EmojiSheetArchive, SparseEmojiSource};
#[cfg(feature = "wgpu")]
pub use glyphs::{GlyphSource, GlyphSyncStats, SparseEmojiLayout};
#[cfg(feature = "wgpu")]
pub use golden::render_wall_golden_offscreen;
pub use golden::WallGoldenScene;
pub use labels::{
    measure_label_width, measure_label_width_cached, pack_label_glyphs, pack_label_glyphs_cached,
    CachedLabelShape, Label, LabelGlyphGpu, LabelHeight, LabelShapeCache,
    DEFAULT_LABEL_CACHE_CAPACITY,
};
pub use metrics::{snap_cell_dimension, CellMetrics, WorldRect};
pub use paper::PaperStyle;
#[cfg(feature = "wgpu")]
pub use renderer::render_replay_offscreen;
#[cfg(feature = "wgpu")]
pub use renderer::{
    render_chrome_pattern_offscreen, render_test_pattern_offscreen, render_wall_to_png,
    render_wall_to_png_with_overlay, TerminalDraw, UploadStats, WallFrame, WallRenderer,
    WallTarget, WALL_DEPTH_FORMAT,
};
pub use shapes::{
    DashStyle, DotShape, LeaderShape, LineShape, PathShape, PolygonShape, RectShape, Shape,
};
pub use style::WallStyle;

/// Convert a 24-bit `0xRRGGBB` sRGB hex colour and `alpha` into normalized sRGB RGBA (`0.0..=1.0`).
pub const fn srgb_hex(hex: u32, alpha: f32) -> [f32; 4] {
    [
        ((hex >> 16) & 0xFF) as f32 / 255.0,
        ((hex >> 8) & 0xFF) as f32 / 255.0,
        (hex & 0xFF) as f32 / 255.0,
        alpha,
    ]
}
