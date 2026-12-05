//! The terminal wall cell renderer (`out/WALL-PLAN-2026-11-26.md`, package D1).
//!
//! Draws [`term_cells::Screen`] grids on an infinite orthographic canvas using
//! wgpu and the engine's Slug glyph atlas, without putting terminals in the
//! static `GlyphField` arena and without depending on `winit`.
//!
//! Pure CPU modules (`metrics`, `cell`, `camera`, `replay`, `test_pattern`) compile
//! under `--no-default-features`; the GPU renderer (`renderer`) is gated on
//! the `wgpu` feature.

pub mod agents;
#[cfg(feature = "windowed")]
pub mod app;
#[cfg(feature = "windowed")]
pub mod focus_publish;
#[cfg(feature = "windowed")]
pub mod keys;
#[cfg(feature = "windowed")]
pub mod latency;
#[cfg(feature = "egui-ui")]
pub mod mount;
#[cfg(feature = "egui-ui")]
pub mod panels;
#[cfg(feature = "windowed")]
pub mod perf;
#[cfg(feature = "windowed")]
pub mod run_mode;
#[cfg(feature = "windowed")]
pub mod script;
#[cfg(feature = "windowed")]
pub mod session;
#[cfg(feature = "egui-ui")]
pub mod ui;
#[cfg(feature = "windowed")]
pub mod wake;
#[cfg(feature = "windowed")]
pub mod window;

#[cfg(feature = "wgpu")]
pub use wall_render::renderer;
pub use wall_render::{
    camera, cell, chrome, describe, glyph_assets, glyphs, golden, labels, metrics, paper, replay,
    shapes, srgb_hex, startup, style, test_pattern,
};

#[cfg(feature = "egui-ui")]
pub use ui::{
    configure_wall_context, show_debug_hud, DebugHudInput, HudTerminalInfo, PaintedUi,
    UiEventOutcome, UiFrame, WallUi,
};
pub use wall_render::{
    apply_hover_link_to_cell, apply_selection_to_cell, dirty_row_ranges,
    dirty_row_ranges_with_overlays, dirty_row_ranges_with_selection, measure_label_width,
    pack_cell, pack_cell_resolved, pack_cell_style, pack_label_glyphs, resolve_cell_glyph,
    resolve_str_glyphs, snap_cell_dimension, snap_row_span_to_wide, CellGpu, CellLinkHover,
    CellMetrics, CellSelection, DashStyle, DotShape, EmojiSheetArchive, Label, LabelGlyphGpu,
    LabelHeight, LeaderShape, LineShape, PaperStyle, PathShape, PolygonShape, RectShape, Shape,
    SparseEmojiSource, WallCamera, WallGoldenScene, WorldRect,
};
#[cfg(feature = "wgpu")]
pub use wall_render::{
    render_chrome_pattern_offscreen, render_replay_offscreen, render_test_pattern_offscreen,
    render_wall_golden_offscreen, render_wall_to_png, render_wall_to_png_with_overlay, GlyphSource,
    GlyphSyncStats, SparseEmojiLayout, TerminalDraw, UploadStats, WallFrame, WallRenderer,
    WallStyle, WallTarget, WALL_DEPTH_FORMAT,
};
