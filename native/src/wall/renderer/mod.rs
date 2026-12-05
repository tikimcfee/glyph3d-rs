//! wgpu cell renderer for the terminal wall (`WallRenderer`).
//!
//! Free of `winit`: draws into whatever colour + depth target views the host
//! provides ([`WallTarget`]). Owns the shared pipelines and uploaded atlas
//! textures (`curves`, `glyphmap`, `emoji`) and caches per-terminal GPU cell
//! buffers so unchanged terminals upload zero bytes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};

use glam::Vec2;
use glyph_font::FamilyId;
use term_cells::Screen;

use crate::config::WallSettings;

use super::cell::{CellGpu, CellLinkHover, CellSelection};
use super::glyphs::GlyphSource;
use super::labels::{Label, LabelGlyphGpu, LabelHeight};
use super::metrics::CellMetrics;
use super::paper::PaperStyle;
use super::shapes::{Shape, ShapeGpu};

mod cells;
mod cursor;
mod frame;
mod offscreen;
mod pipelines;
mod setup;
mod shader_watch;
#[cfg(test)]
mod tests;

pub use offscreen::{
    render_chrome_pattern_offscreen, render_test_pattern_offscreen, render_wall_to_png,
    render_wall_to_png_with_overlay,
};

use cells::TerminalGpu;
use cursor::CursorBlinkState;
use frame::DrawRun;
use pipelines::{CellPipelines, ShapePipelines};
use setup::make_shared_bg;
use shader_watch::ShaderWatcher;

/// Depth texture format expected by [`WallRenderer`] (reverse-Z, clear 0.0).
pub const WALL_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Render target views and physical-pixel dimensions given to [`WallRenderer::render`].
pub struct WallTarget<'a> {
    pub color_view: &'a wgpu::TextureView,
    pub depth_view: &'a wgpu::TextureView,
    pub width: u32,
    pub height: u32,
}

/// Visual style knobs for the wall canvas and terminals (seeded from `[wall]` in `config/defaults.toml`).
#[derive(Clone, Debug, PartialEq)]
pub struct WallStyle {
    pub clear_color: [f32; 4],
    pub panel_opacity: f32,
    pub panel_padding: f32,
    pub border_width_px: f32,
    pub border_focused_scale: f32,
    pub border_focused_color: [f32; 4],
    pub border_unfocused_color: [f32; 4],
    pub cursor_color: [f32; 4],
    pub cursor_fill_opacity: f32,
    pub cursor_border_px: f32,
    pub cursor_blink_ms: u32,
    pub greek_px: f32,
    pub underline_y: f32,
    pub strike_y: f32,
    pub line_thickness: f32,
    pub line_thickness_scale: f32,
    pub underline_raise: f32,
    pub curly_amplitude: f32,
    pub dim_alpha: f32,
    /// Physical pixels per cell row below which terminals skip cell fill/ink/cursor
    /// passes and draw their mean-ink-tinted panel only (`0.0` = always draw cells).
    pub show_glyphs_px: f32,
    /// Multiplier on mean ink coverage for far-zoom panel tint (`[lod] backdrop_gain`).
    pub far_backdrop_gain: f32,
    /// Corner radius of a terminal's panel in physical px (`0.0` = square; the
    /// wall's `cornerRadius`). The shader rounds less on a panel too small for it.
    pub panel_corner_radius_px: f32,
}

impl From<&WallSettings> for WallStyle {
    fn from(s: &WallSettings) -> Self {
        let lod = &crate::config::settings().lod;
        Self {
            clear_color: s.clear_color,
            panel_opacity: s.panel_opacity,
            panel_padding: s.panel_padding,
            border_width_px: s.border_width_px,
            border_focused_scale: s.border_focused_scale,
            border_focused_color: s.border_focused_color,
            border_unfocused_color: s.border_unfocused_color,
            cursor_color: s.cursor_color,
            cursor_fill_opacity: s.cursor_fill_opacity,
            cursor_border_px: s.cursor_border_px,
            cursor_blink_ms: s.cursor_blink_ms,
            greek_px: s.greek_px,
            underline_y: s.underline_y,
            strike_y: s.strike_y,
            line_thickness: s.line_thickness,
            line_thickness_scale: s.line_thickness_scale,
            underline_raise: s.underline_raise,
            curly_amplitude: s.curly_amplitude,
            dim_alpha: s.dim_alpha,
            show_glyphs_px: lod.show_glyphs_px,
            far_backdrop_gain: lod.backdrop_gain,
            panel_corner_radius_px: 0.0,
        }
    }
}

impl Default for WallStyle {
    fn default() -> Self {
        Self::from(&crate::config::settings().wall)
    }
}

/// One terminal submitted to [`WallRenderer::render`].
pub struct TerminalDraw<'a> {
    /// Stable caller-chosen key identifying this terminal across frames (for GPU buffer caching).
    pub id: u64,
    /// Current screen snapshot. Uploaded only when `screen.generation` advances.
    pub screen: &'a Screen,
    /// Top-left corner of cell `(0, 0)` in world space (+X right, +Y up).
    pub position: Vec2,
    /// World depth; larger `z` is nearer to the camera and covers smaller `z`.
    pub z: f32,
    /// Uniform world-space scale for this terminal (`1.0` = default cell size).
    /// Scales cells, panel padding, fills, style lines, and cursor around `position`.
    pub scale: f32,
    /// Whether this terminal holds keyboard focus (solid cursor + focused border).
    pub focused: bool,
    /// Optional per-terminal panel opacity override (`None` = [`WallStyle::panel_opacity`]).
    pub panel_opacity: Option<f32>,
    /// Optional per-terminal border colour override (packed sRGB RGBA8; `None` = focus/unfocused style).
    pub border_color: Option<u32>,
    /// Optional cell-coordinate text selection highlight (linear stream or column block).
    pub selection: Option<CellSelection>,
    /// Optional cell-coordinate hovered hyperlink range drawn as a single underline.
    pub hover_link: Option<CellLinkHover>,
    /// Keep the panel's top corners square (a title bar sits on them and
    /// rounds its own); the bottom ones round by `panel_corner_radius_px`.
    pub square_top: bool,
    /// The panel's world size as the wall frames it (`None` = the screen's own
    /// cols and rows). While a resize waits on the program's reflow the screen
    /// is the old size: the panel draws at this one, and the text is clipped to it.
    pub frame_size: Option<Vec2>,
}

/// Complete description of one wall frame submitted to [`WallRenderer::render`].
#[derive(Default)]
pub struct WallFrame<'a> {
    /// Optional drafting paper (canvas clear colour + discrete minor/major grid).
    /// When `None`, `render` clears to [`WallStyle::clear_color`] without grid lines.
    pub paper: Option<&'a PaperStyle>,
    /// Live or static terminals to draw (sorted internally back-to-front by `z`).
    pub terminals: &'a [TerminalDraw<'a>],
    /// World-space 2D chrome shapes (group frames, title bar strips, selection outlines,
    /// lassos, drop outlines, map label pills and leaders), interleaved by `z`.
    pub shapes: &'a [Shape],
    /// World-space or screen-pixel text labels (title bar names, group headers, map labels),
    /// rendered with the cell pass's Slug shader and interleaved by `z`.
    pub labels: &'a [Label<'a>],
}

/// Per-frame GPU upload counters returned by [`WallRenderer::prepare`] / [`WallRenderer::render`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadStats {
    /// Visible terminals included in the draw list (off-screen culled terminals excluded).
    pub terminals_drawn: usize,
    /// Terminals whose cell buffer received at least one row upload this frame.
    pub terminals_uploaded: usize,
    /// Total cell rows uploaded across all terminals this frame.
    pub rows_uploaded: usize,
    /// Total `queue.write_buffer` calls issued for cell buffers (coalesced dirty runs).
    pub write_calls: usize,
}

/// Shared wgpu cell renderer for any number of live terminals.
pub struct WallRenderer {
    glyphs: GlyphSource,
    metrics: CellMetrics,
    style: WallStyle,
    color_format: wgpu::TextureFormat,
    pipeline_cache: Option<(Arc<wgpu::PipelineCache>, PathBuf)>,
    paper_buf: wgpu::Buffer,
    paper_bg: wgpu::BindGroup,
    paper_pl: wgpu::PipelineLayout,
    paper_pipeline: wgpu::RenderPipeline,
    draw_paper: bool,
    shape_frame_buf: wgpu::Buffer,
    shapes_bgl: wgpu::BindGroupLayout,
    shapes_buf: wgpu::Buffer,
    shapes_cap: usize,
    shapes_bg: wgpu::BindGroup,
    shape_pl: wgpu::PipelineLayout,
    shape_pipelines: Option<ShapePipelines>,
    pending_shapes: Option<mpsc::Receiver<ShapePipelines>>,
    frame_buf: wgpu::Buffer,
    quad_index_buf: wgpu::Buffer,
    shared_bgl: wgpu::BindGroupLayout,
    emoji_sampler: wgpu::Sampler,
    shared_bg: wgpu::BindGroup,
    term_bgl: wgpu::BindGroupLayout,
    labels_bgl: wgpu::BindGroupLayout,
    labels_buf: wgpu::Buffer,
    labels_cap: usize,
    labels_bg: wgpu::BindGroup,
    cell_pl: wgpu::PipelineLayout,
    label_pl: wgpu::PipelineLayout,
    cell_pipelines: Option<CellPipelines>,
    pending_cells: Option<mpsc::Receiver<CellPipelines>>,
    shader_watcher: Option<ShaderWatcher>,
    terminals: HashMap<u64, TerminalGpu>,
    pack_scratch: Vec<CellGpu>,
    shape_scratch: Vec<ShapeGpu>,
    label_scratch: Vec<LabelGlyphGpu>,
    draw_runs: Vec<DrawRun>,
    last_culled_terminals: usize,
    last_far_lod_terminals: usize,
    cursor_blink: CursorBlinkState,
}

impl WallRenderer {
    /// Build a `WallRenderer` synchronously (all three shader pipeline groups compiled up front).
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        emoji_sheet: &Path,
        color_format: wgpu::TextureFormat,
        style: WallStyle,
    ) -> Self {
        Self::new_internal(device, queue, None, emoji_sheet, color_format, style, None)
    }

    /// Build a `WallRenderer` optimized for fast time-to-first-frame: compiles only the paper
    /// pipeline synchronously so Frame 1 paints immediately, while compiling `wall_shapes.wgsl`
    /// and `wall_cells.wgsl` in parallel on background threads (using a persisted
    /// `wgpu::PipelineCache` on Vulkan when supported) and invoking `wake` as each lands.
    pub fn new_fast(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        adapter: &wgpu::Adapter,
        emoji_sheet: &Path,
        color_format: wgpu::TextureFormat,
        style: WallStyle,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::new_internal(
            device,
            queue,
            Some(adapter),
            emoji_sheet,
            color_format,
            style,
            Some(wake),
        )
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    /// Underlying runtime [`GlyphSource`] (active font family, Slug atlas, GPU textures).
    pub fn glyphs(&self) -> &GlyphSource {
        &self.glyphs
    }

    /// Mutable access to the runtime [`GlyphSource`].
    pub fn glyphs_mut(&mut self) -> &mut GlyphSource {
        &mut self.glyphs
    }

    /// Active font family used by all terminals and canvas labels (default: Monaspace Neon).
    pub fn font_family(&self) -> FamilyId {
        self.glyphs.family()
    }

    /// Select the active font family by id (`"monaspace-neon"`, `"cousine"`, `"monaspace-argon"`).
    ///
    /// Updates [`Self::metrics`] and [`WallStyle`] line metrics to match the new family and
    /// marks every cached terminal for full re-pack on the next [`Self::prepare`].
    pub fn set_font_family(&mut self, name: &str) -> bool {
        let Some(id) = self.glyphs.family_id(name) else {
            return false;
        };
        self.set_font_family_id(id);
        true
    }

    /// Select the active font family by [`FamilyId`], updating cell/line metrics and
    /// forcing cached terminals to re-pack against the new family's slots.
    pub fn set_font_family_id(&mut self, family: FamilyId) {
        if self.glyphs.family() == family {
            return;
        }
        self.glyphs.set_family_id(family);
        self.metrics = self.glyphs.cell_metrics();
        self.glyphs.apply_line_metrics(&mut self.style);
        for gpu in self.terminals.values_mut() {
            gpu.force_repack = true;
        }
    }

    /// Load a bundled or installed system font family by name with `line_height_scale` at run
    /// time, dropping the previous atlas and GPU textures, rebuilding the shared bind group,
    /// re-measuring cell & line metrics, and forcing every cached terminal to re-pack.
    ///
    /// On error (e.g. a family name that is not installed), leaves the current family, atlas,
    /// metrics, and bind group completely untouched.
    pub fn reload_font(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        family_name: &str,
        line_height_scale: f64,
    ) -> Result<bool, glyph_font::FontError> {
        let changed = self
            .glyphs
            .reload_family(device, queue, family_name, line_height_scale)?;
        if !changed {
            return Ok(false);
        }
        self.metrics = self.glyphs.cell_metrics();
        self.glyphs.apply_line_metrics(&mut self.style);
        self.shared_bg = make_shared_bg(
            device,
            &self.shared_bgl,
            &self.frame_buf,
            &self.glyphs,
            &self.emoji_sampler,
        );
        for gpu in self.terminals.values_mut() {
            gpu.force_repack = true;
        }
        Ok(true)
    }

    /// Measure the unclipped world width of `text` drawn at `height` under `zoom`.
    pub fn measure_label_width(&mut self, text: &str, height: LabelHeight, zoom: f32) -> f32 {
        self.glyphs
            .measure_label_width(text, height.resolve_world(zoom))
    }

    pub fn style(&self) -> &WallStyle {
        &self.style
    }

    pub fn style_mut(&mut self) -> &mut WallStyle {
        &mut self.style
    }
}
