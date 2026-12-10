//! World-space and screen-pixel text labels drawn through the cell pass's Slug shader.
//!
//! Used for terminal title bars, group headers, and map labels. All glyph quads
//! share the exact `fs_ink` fragment shader in `crates/wall-render/shaders/wall_cells.wgsl`
//! via `vs_label`, preserving Slug vector coverage, colour emoji sampling, and
//! exact world-rect clipping with zero duplicated outline code.

use std::borrow::Cow;
use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use glam::Vec2;
use glyph_font::{FamilyId, FontAtlas};

use super::cell::{resolve_str_glyphs, GLYPH_ID_MASK};
use super::metrics::{CellMetrics, WorldRect};

/// Line height specification for a [`Label`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LabelHeight {
    /// Fixed line height in world units (scales with camera zoom).
    World(f32),
    /// Fixed line height in physical screen pixels (constant visual size at any zoom).
    ScreenPx(f32),
    /// Fixed physical screen-pixel height capped at `max_world` world units
    /// (title bars stay constant pixel height until zooming far out).
    ScreenPxCapped { px: f32, max_world: f32 },
}

impl LabelHeight {
    /// Resolve this height specification to world units at `zoom` (physical px per world unit).
    pub fn resolve_world(self, zoom: f32) -> f32 {
        match self {
            Self::World(h) => {
                if h.is_finite() && h > 0.0 {
                    h
                } else {
                    0.0
                }
            }
            Self::ScreenPx(px) => {
                if px.is_finite() && px > 0.0 && zoom.is_finite() && zoom > 0.0 {
                    px / zoom
                } else {
                    0.0
                }
            }
            Self::ScreenPxCapped { px, max_world } => {
                if px.is_finite()
                    && px > 0.0
                    && max_world.is_finite()
                    && max_world > 0.0
                    && zoom.is_finite()
                    && zoom > 0.0
                {
                    (px / zoom).min(max_world)
                } else {
                    0.0
                }
            }
        }
    }
}

/// One single-line text label drawn in world space at a world `z`.
#[derive(Clone, Debug, PartialEq)]
pub struct Label<'a> {
    /// UTF-8 text to draw.
    pub text: Cow<'a, str>,
    /// Top-left corner of the text line in world space (+X right, +Y up).
    pub position: Vec2,
    /// Line height in world units or physical screen pixels.
    pub height: LabelHeight,
    /// Foreground colour (sRGB 0..1 RGBA).
    pub color: [f32; 4],
    /// World depth (larger `z` is nearer and covers smaller `z`).
    pub z: f32,
    /// Optional world-space clip rectangle; glyphs outside are skipped and
    /// glyphs crossing an edge are clipped at exact world boundaries.
    pub clip: Option<WorldRect>,
}

impl<'a> Label<'a> {
    /// Construct an unclipped label from borrowed or owned text.
    pub fn new(
        text: impl Into<Cow<'a, str>>,
        position: Vec2,
        height: LabelHeight,
        color: [f32; 4],
        z: f32,
    ) -> Self {
        Self {
            text: text.into(),
            position,
            height,
            color,
            z,
            clip: None,
        }
    }

    /// Clip this label to `rect` in world space.
    pub fn with_clip(mut self, rect: WorldRect) -> Self {
        self.clip = Some(rect);
        self
    }
}

/// Compact 48-byte per-glyph GPU instance read by `vs_label` in `wall_cells.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct LabelGlyphGpu {
    /// Unclipped glyph quad in world space: `[x0, y0, x1, y1]`.
    pub rect: [f32; 4],
    /// Clipped UV sub-window inside `[0, 1]^2`: `[u0, v0, u1, v1]`.
    pub uv_clip: [f32; 4],
    /// World depth.
    pub z: f32,
    /// Atlas glyph slot id.
    pub glyph_id: u32,
    /// Packed sRGB RGBA8 foreground colour (red in low byte, alpha in high byte).
    pub fg_rgba: u32,
    /// Column span (`1` = normal, `2` = wide / emoji).
    pub span_cols: u32,
}

/// Pack an sRGB `[f32; 4]` colour (`0.0..=1.0`) into RGBA8 (`red` in low byte).
pub fn pack_srgb_rgba8(color: [f32; 4]) -> u32 {
    let r = (color[0].clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (color[1].clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (color[2].clamp(0.0, 1.0) * 255.0).round() as u32;
    let a = (color[3].clamp(0.0, 1.0) * 255.0).round() as u32;
    r | (g << 8) | (b << 16) | (a << 24)
}

/// Default maximum number of `(FamilyId, text)` entries retained in a [`LabelShapeCache`].
pub const DEFAULT_LABEL_CACHE_CAPACITY: usize = 4_096;

/// Cached glyph-resolution result for one `(FamilyId, text)` pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedLabelShape {
    /// Total terminal columns occupied by `text` (sum of glyph spans).
    pub total_cols: u32,
    /// Resolved `(glyph_id, span_cols)` sequence matching [`resolve_str_glyphs`].
    pub glyphs: Vec<(u32, u8)>,
}

/// Cross-frame cache mapping `(FamilyId, &str)` -> [`CachedLabelShape`] with zero heap
/// allocation on cache hits.
///
/// Automatically clears itself whenever [`FontAtlas::routing_epoch`] changes (font reload
/// or emoji-source swap), and clears on reaching `max_entries` so dynamic labels stay
/// memory-bounded.
#[derive(Clone, Debug)]
pub struct LabelShapeCache {
    atlas_epoch: u64,
    max_entries: usize,
    total_entries: usize,
    by_family: HashMap<FamilyId, HashMap<String, CachedLabelShape>>,
}

impl Default for LabelShapeCache {
    fn default() -> Self {
        Self::new(DEFAULT_LABEL_CACHE_CAPACITY)
    }
}

impl LabelShapeCache {
    /// Construct an empty cache bounded to `max_entries.max(1)` entries.
    pub fn new(max_entries: usize) -> Self {
        Self {
            atlas_epoch: 0,
            max_entries: max_entries.max(1),
            total_entries: 0,
            by_family: HashMap::new(),
        }
    }

    /// Drop all cached entries.
    pub fn clear(&mut self) {
        self.by_family.clear();
        self.total_entries = 0;
    }

    /// Number of currently cached `(FamilyId, text)` entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.total_entries
    }

    /// Whether the cache currently holds zero entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total_entries == 0
    }

    #[inline]
    fn sync_epoch(&mut self, atlas: &FontAtlas) {
        let epoch = atlas.routing_epoch();
        if self.atlas_epoch != epoch {
            self.clear();
            self.atlas_epoch = epoch;
        }
    }

    /// Look up or resolve `text` in `(atlas, family)` and pass the cached shape to `f`,
    /// doing one hash lookup and zero heap allocations on hit.
    #[inline]
    pub fn with_shape<R>(
        &mut self,
        atlas: &mut FontAtlas,
        family: FamilyId,
        text: &str,
        f: impl FnOnce(&CachedLabelShape) -> R,
    ) -> R {
        self.sync_epoch(atlas);
        if let Some(cached) = self.by_family.get(&family).and_then(|m| m.get(text)) {
            return f(cached);
        }
        let cached = self.insert_miss(atlas, family, text);
        f(cached)
    }

    fn insert_miss(
        &mut self,
        atlas: &mut FontAtlas,
        family: FamilyId,
        text: &str,
    ) -> &CachedLabelShape {
        if self.total_entries >= self.max_entries {
            self.clear();
        }
        let mut total_cols = 0u32;
        let mut glyphs = Vec::new();
        resolve_str_glyphs(atlas, family, text, |gid, span| {
            total_cols += u32::from(span);
            glyphs.push((gid, span));
        });
        let shaped = CachedLabelShape { total_cols, glyphs };
        let map = self.by_family.entry(family).or_default();
        self.total_entries += 1;
        map.entry(text.to_owned()).or_insert(shaped)
    }
}

/// Measure the unclipped world width of `text` drawn at `height_world`.
pub fn measure_label_width(
    metrics: CellMetrics,
    atlas: &mut FontAtlas,
    family: FamilyId,
    text: &str,
    height_world: f32,
) -> f32 {
    if !height_world.is_finite() || height_world <= 0.0 || text.is_empty() {
        return 0.0;
    }
    let aspect = metrics.cell_width / metrics.cell_height.max(1e-6);
    let cell_w = height_world * aspect;
    let mut cols = 0u32;
    resolve_str_glyphs(atlas, family, text, |_gid, span| {
        cols += u32::from(span);
    });
    cols as f32 * cell_w
}

/// Cached variant of [`measure_label_width`] backed by a cross-frame [`LabelShapeCache`].
pub fn measure_label_width_cached(
    metrics: CellMetrics,
    atlas: &mut FontAtlas,
    cache: &mut LabelShapeCache,
    family: FamilyId,
    text: &str,
    height_world: f32,
) -> f32 {
    if !height_world.is_finite() || height_world <= 0.0 || text.is_empty() {
        return 0.0;
    }
    let aspect = metrics.cell_width / metrics.cell_height.max(1e-6);
    let cell_w = height_world * aspect;
    let cols = cache.with_shape(atlas, family, text, |shaped| shaped.total_cols);
    cols as f32 * cell_w
}

#[expect(
    clippy::too_many_arguments,
    reason = "inline glyph-quad packer shared identically between uncached and cached label loops"
)]
#[inline]
fn emit_label_glyph(
    label: &Label<'_>,
    cell_w: f32,
    y0: f32,
    y1: f32,
    fg_rgba: u32,
    col: &mut u32,
    gid: u32,
    span: u8,
    emit: &mut impl FnMut(LabelGlyphGpu),
) {
    let span_u32 = u32::from(span);
    let x0 = label.position.x + *col as f32 * cell_w;
    let x1 = label.position.x + (*col + span_u32) as f32 * cell_w;
    *col += span_u32;

    if gid == 0 {
        return;
    }

    let uv_clip = if let Some(clip) = label.clip {
        let nx0 = x0.max(clip.min.x);
        let nx1 = x1.min(clip.max.x);
        let ny0 = y0.max(clip.min.y);
        let ny1 = y1.min(clip.max.y);
        if nx0 >= nx1 || ny0 >= ny1 {
            return;
        }
        let w = (x1 - x0).max(1e-6);
        let h = (y1 - y0).max(1e-6);
        [
            (nx0 - x0) / w,
            (ny0 - y0) / h,
            (nx1 - x0) / w,
            (ny1 - y0) / h,
        ]
    } else {
        [0.0, 0.0, 1.0, 1.0]
    };

    emit(LabelGlyphGpu {
        rect: [x0, y0, x1, y1],
        uv_clip,
        z: label.z,
        glyph_id: gid & GLYPH_ID_MASK,
        fg_rgba,
        span_cols: span_u32,
    });
}

/// Expand `label` into clipped [`LabelGlyphGpu`] instances, invoking `emit` for
/// each visible non-blank glyph.
pub fn pack_label_glyphs(
    metrics: CellMetrics,
    atlas: &mut FontAtlas,
    family: FamilyId,
    label: &Label<'_>,
    zoom: f32,
    mut emit: impl FnMut(LabelGlyphGpu),
) {
    let height_world = label.height.resolve_world(zoom);
    if height_world <= 0.0 || label.color[3] <= 0.0 || label.text.is_empty() {
        return;
    }

    let aspect = metrics.cell_width / metrics.cell_height.max(1e-6);
    let cell_w = height_world * aspect;
    let y1 = label.position.y;
    let y0 = y1 - height_world;
    let fg_rgba = pack_srgb_rgba8(label.color);

    // Early vertical clip check for the whole single-line label.
    if let Some(clip) = label.clip {
        if y0 >= clip.max.y || y1 <= clip.min.y {
            return;
        }
    }

    let mut col = 0u32;
    resolve_str_glyphs(atlas, family, &label.text, |gid, span| {
        emit_label_glyph(
            label, cell_w, y0, y1, fg_rgba, &mut col, gid, span, &mut emit,
        );
    });
}

/// Cached variant of [`pack_label_glyphs`] backed by a cross-frame [`LabelShapeCache`].
pub fn pack_label_glyphs_cached(
    metrics: CellMetrics,
    atlas: &mut FontAtlas,
    cache: &mut LabelShapeCache,
    family: FamilyId,
    label: &Label<'_>,
    zoom: f32,
    mut emit: impl FnMut(LabelGlyphGpu),
) {
    let height_world = label.height.resolve_world(zoom);
    if height_world <= 0.0 || label.color[3] <= 0.0 || label.text.is_empty() {
        return;
    }

    let aspect = metrics.cell_width / metrics.cell_height.max(1e-6);
    let cell_w = height_world * aspect;
    let y1 = label.position.y;
    let y0 = y1 - height_world;
    let fg_rgba = pack_srgb_rgba8(label.color);

    // Early vertical clip check for the whole single-line label.
    if let Some(clip) = label.clip {
        if y0 >= clip.max.y || y1 <= clip.min.y {
            return;
        }
    }

    cache.with_shape(atlas, family, &label.text, |shaped| {
        let mut col = 0u32;
        for &(gid, span) in &shaped.glyphs {
            emit_label_glyph(
                label, cell_w, y0, y1, fg_rgba, &mut col, gid, span, &mut emit,
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_glyph_gpu_size_is_48_bytes() {
        assert_eq!(std::mem::size_of::<LabelGlyphGpu>(), 48);
    }

    #[test]
    fn label_height_resolves_world_screen_px_and_capped() {
        assert_eq!(LabelHeight::World(1.5).resolve_world(20.0), 1.5);
        assert!((LabelHeight::ScreenPx(12.0).resolve_world(24.0) - 0.5).abs() < 1e-6);
        // Uncapped when zoomed in (12 / 24 = 0.5 <= 2.0), capped when zoomed out (12 / 2 = 6.0 -> 2.0).
        let capped = LabelHeight::ScreenPxCapped {
            px: 12.0,
            max_world: 2.0,
        };
        assert!((capped.resolve_world(24.0) - 0.5).abs() < 1e-6);
        assert_eq!(capped.resolve_world(2.0), 2.0);
    }

    #[test]
    fn pack_label_glyphs_clips_partially_and_drops_outside_glyphs() {
        let specs = glyph_font::default_font_chain(&crate::glyph_assets::default_fonts_dir());
        let mut atlas = FontAtlas::load(&specs).expect("load default font chain");
        let family = atlas
            .family_id(glyph_font::MONASPACE_NEON_FAMILY)
            .unwrap_or_else(|| atlas.default_family());
        let fm = atlas.family_metrics(family);
        let raw_w = (f64::from(fm.advance_fu) * f64::from(glyph_text::text::CELL_HEIGHT_WORLD)
            / fm.extents.em_height()) as f32;
        let metrics = CellMetrics::snapped(raw_w, glyph_text::text::CELL_HEIGHT_WORLD);
        let cw = metrics.cell_width;
        // 4 characters "ABCD" at height 1.0 -> x spans [0, 4*cw], y spans [-1, 0].
        // Clip at x = [0.5*cw, 2.5*cw]: A is right-half clipped [0.5, 1.0], B is full [0, 1],
        // C is left-half clipped [0, 0.5], D is completely dropped.
        let label =
            Label::new("ABCD", Vec2::ZERO, LabelHeight::World(1.0), [1.0; 4], 3.0).with_clip(
                WorldRect::new(Vec2::new(0.5 * cw, -1.0), Vec2::new(2.5 * cw, 0.0)),
            );
        let mut out = Vec::new();
        pack_label_glyphs(metrics, &mut atlas, family, &label, 20.0, |g| out.push(g));
        assert_eq!(out.len(), 3, "D should be clipped out");
        assert!((out[0].uv_clip[0] - 0.5).abs() < 1e-4 && (out[0].uv_clip[2] - 1.0).abs() < 1e-4);
        assert_eq!(out[1].uv_clip, [0.0, 0.0, 1.0, 1.0]);
        assert!((out[2].uv_clip[0] - 0.0).abs() < 1e-4 && (out[2].uv_clip[2] - 0.5).abs() < 1e-4);

        let full_w = measure_label_width(metrics, &mut atlas, family, "ABCD", 1.0);
        assert!((full_w - 4.0 * cw).abs() < 1e-5);
    }

    #[test]
    #[ignore = "baseline microbench for Bet B1; run in --release with -- --ignored --nocapture"]
    fn bench_b1_label_shaping_200_headers() {
        use std::hint::black_box;
        use std::time::Instant;

        const HEADERS: usize = 200;
        const FRAMES: usize = 500;

        let specs = glyph_font::default_font_chain(&crate::glyph_assets::default_fonts_dir());
        let mut atlas = FontAtlas::load(&specs).expect("load default font chain");
        let family = atlas
            .family_id(glyph_font::MONASPACE_NEON_FAMILY)
            .unwrap_or_else(|| atlas.default_family());
        let fm = atlas.family_metrics(family);
        let raw_w = (f64::from(fm.advance_fu) * f64::from(glyph_text::text::CELL_HEIGHT_WORLD)
            / fm.extents.em_height()) as f32;
        let metrics = CellMetrics::snapped(raw_w, glyph_text::text::CELL_HEIGHT_WORLD);

        let header_texts: Vec<String> = (0..HEADERS)
            .map(|i| match i % 4 {
                0 => format!("agent-worker-{i:03} [running] 120x40"),
                1 => format!("agent-worker-{i:03} · running"),
                2 => format!("worker-node-{i:02} · 120×40 • → …"),
                _ => format!("🔥 build-lane-{i:02} ✅"),
            })
            .collect();

        let zoom = 16.0f32;
        let height = LabelHeight::ScreenPxCapped {
            px: 12.0,
            max_world: 1.5,
        };
        let height_world = height.resolve_world(zoom);
        let clip = WorldRect::new(Vec2::new(0.0, -2.0), Vec2::new(36.0, 0.0));
        let labels: Vec<Label<'_>> = header_texts
            .iter()
            .enumerate()
            .map(|(i, text)| {
                Label::new(
                    text.as_str(),
                    Vec2::new(0.0, 0.0),
                    height,
                    [0.9, 0.92, 0.96, 1.0],
                    1.0 + i as f32 * 0.001,
                )
                .with_clip(clip)
            })
            .collect();

        let mut cache = LabelShapeCache::default();
        let mut glyph_buf: Vec<LabelGlyphGpu> = Vec::with_capacity(HEADERS * 40);
        let mut ref_buf: Vec<LabelGlyphGpu> = Vec::with_capacity(HEADERS * 40);

        // Warmup 1 full frame + verify exact glyph-for-glyph and width parity against uncached.
        for label in &labels {
            let w_ref = measure_label_width(metrics, &mut atlas, family, &label.text, height_world);
            let w_cached = measure_label_width_cached(
                metrics,
                &mut atlas,
                &mut cache,
                family,
                &label.text,
                height_world,
            );
            assert_eq!(w_cached.to_bits(), w_ref.to_bits());
            let _ = measure_label_width_cached(
                metrics,
                &mut atlas,
                &mut cache,
                family,
                &label.text,
                height_world * 0.9,
            );
            pack_label_glyphs(metrics, &mut atlas, family, label, zoom, |g| {
                ref_buf.push(g);
            });
            pack_label_glyphs_cached(metrics, &mut atlas, &mut cache, family, label, zoom, |g| {
                glyph_buf.push(g);
            });
        }
        assert!(!glyph_buf.is_empty());
        assert_eq!(glyph_buf, ref_buf, "cached packing must match uncached");
        assert_eq!(cache.len(), HEADERS);

        // 1. Cached steady-state path (live WallRenderer + ChromeFonts hot path).
        let mut frame_ns = Vec::with_capacity(FRAMES);
        let total_start = Instant::now();
        for _ in 0..FRAMES {
            let t0 = Instant::now();
            glyph_buf.clear();
            let mut width_acc = 0.0f32;
            for label in &labels {
                width_acc += measure_label_width_cached(
                    metrics,
                    &mut atlas,
                    &mut cache,
                    family,
                    black_box(label.text.as_ref()),
                    height_world,
                );
                width_acc += measure_label_width_cached(
                    metrics,
                    &mut atlas,
                    &mut cache,
                    family,
                    black_box(label.text.as_ref()),
                    height_world * 0.9,
                );
                pack_label_glyphs_cached(
                    metrics,
                    &mut atlas,
                    &mut cache,
                    family,
                    black_box(label),
                    zoom,
                    |g| glyph_buf.push(g),
                );
            }
            let elapsed = t0.elapsed().as_nanos();
            black_box((width_acc, glyph_buf.len(), glyph_buf.last().copied()));
            frame_ns.push(elapsed);
        }
        let total_ms = total_start.elapsed().as_secs_f64() * 1e3;

        frame_ns.sort_unstable();
        let p50_us = frame_ns[FRAMES / 2] as f64 / 1e3;
        let p95_us = frame_ns[((FRAMES - 1) * 95) / 100] as f64 / 1e3;
        let mean_us = (frame_ns.iter().sum::<u128>() as f64 / FRAMES as f64) / 1e3;
        println!(
            "bench_b1_label_shaping_200_headers [cached] headers={HEADERS} frames={FRAMES}: \
             p50={p50_us:.1} us/frame p95={p95_us:.1} us/frame mean={mean_us:.1} us/frame \
             total={total_ms:.2} ms (glyphs/frame={})",
            glyph_buf.len(),
        );

        // 2. Uncached reference baseline in the same run for direct A/B check.
        let mut uncached_ns = Vec::with_capacity(FRAMES);
        let uncached_start = Instant::now();
        for _ in 0..FRAMES {
            let t0 = Instant::now();
            ref_buf.clear();
            let mut width_acc = 0.0f32;
            for label in &labels {
                width_acc += measure_label_width(
                    metrics,
                    &mut atlas,
                    family,
                    black_box(label.text.as_ref()),
                    height_world,
                );
                width_acc += measure_label_width(
                    metrics,
                    &mut atlas,
                    family,
                    black_box(label.text.as_ref()),
                    height_world * 0.9,
                );
                pack_label_glyphs(metrics, &mut atlas, family, black_box(label), zoom, |g| {
                    ref_buf.push(g);
                });
            }
            let elapsed = t0.elapsed().as_nanos();
            black_box((width_acc, ref_buf.len(), ref_buf.last().copied()));
            uncached_ns.push(elapsed);
        }
        let uncached_total_ms = uncached_start.elapsed().as_secs_f64() * 1e3;
        assert_eq!(glyph_buf, ref_buf);

        uncached_ns.sort_unstable();
        let u_p50_us = uncached_ns[FRAMES / 2] as f64 / 1e3;
        let u_p95_us = uncached_ns[((FRAMES - 1) * 95) / 100] as f64 / 1e3;
        let u_mean_us = (uncached_ns.iter().sum::<u128>() as f64 / FRAMES as f64) / 1e3;
        println!(
            "bench_b1_label_shaping_200_headers [uncached] headers={HEADERS} frames={FRAMES}: \
             p50={u_p50_us:.1} us/frame p95={u_p95_us:.1} us/frame mean={u_mean_us:.1} us/frame \
             total={uncached_total_ms:.2} ms (glyphs/frame={})",
            ref_buf.len(),
        );
    }

    #[test]
    fn label_shape_cache_matches_uncached_and_invalidates_on_epoch_and_cap() {
        use std::sync::Arc;

        let specs = glyph_font::default_font_chain(&crate::glyph_assets::default_fonts_dir());
        let mut atlas = FontAtlas::load(&specs).expect("load default font chain");
        let neon = atlas
            .family_id(glyph_font::MONASPACE_NEON_FAMILY)
            .unwrap_or_else(|| atlas.default_family());
        let cousine = atlas
            .family_id(glyph_font::DEFAULT_FONT_FAMILY)
            .unwrap_or_else(|| atlas.default_family());
        let fm = atlas.family_metrics(neon);
        let raw_w = (f64::from(fm.advance_fu) * f64::from(glyph_text::text::CELL_HEIGHT_WORLD)
            / fm.extents.em_height()) as f32;
        let metrics = CellMetrics::snapped(raw_w, glyph_text::text::CELL_HEIGHT_WORLD);

        let samples = [
            "agent-worker-001 [running]",
            "worker · 120×40 • → …",
            "cafe\u{0301} & a\u{0308}",
            "🔥 build-lane ✅",
            "\u{2764}\u{FE0F} status",
        ];
        let mut cache = LabelShapeCache::default();
        let clip = WorldRect::new(Vec2::new(0.0, -2.0), Vec2::new(20.0, 0.0));

        // Exact glyph-for-glyph and width parity across both miss and hit calls.
        for &text in &samples {
            let label = Label::new(text, Vec2::ZERO, LabelHeight::World(1.0), [1.0; 4], 2.0)
                .with_clip(clip);
            let w_ref = measure_label_width(metrics, &mut atlas, neon, text, 1.0);
            let mut g_ref = Vec::new();
            pack_label_glyphs(metrics, &mut atlas, neon, &label, 16.0, |g| g_ref.push(g));

            for _ in 0..2 {
                let w_c =
                    measure_label_width_cached(metrics, &mut atlas, &mut cache, neon, text, 1.0);
                let mut g_c = Vec::new();
                pack_label_glyphs_cached(
                    metrics,
                    &mut atlas,
                    &mut cache,
                    neon,
                    &label,
                    16.0,
                    |g| {
                        g_c.push(g);
                    },
                );
                assert_eq!(w_c.to_bits(), w_ref.to_bits());
                assert_eq!(g_c, g_ref);
            }
        }
        assert_eq!(cache.len(), samples.len());

        // Family isolation: caching under a second family adds distinct entries.
        if cousine != neon {
            let w_ref = measure_label_width(metrics, &mut atlas, cousine, samples[0], 1.0);
            let w_c = measure_label_width_cached(
                metrics, &mut atlas, &mut cache, cousine, samples[0], 1.0,
            );
            assert_eq!(w_c.to_bits(), w_ref.to_bits());
            assert_eq!(cache.len(), samples.len() + 1);
        }

        // Changing emoji source bumps FontAtlas::routing_epoch and invalidates the cache.
        let emoji_path = glyph_text::default_emoji_sheet();
        let archive = Arc::new(crate::glyph_assets::EmojiSheetArchive::load(&emoji_path));
        let sparse = Arc::new(crate::glyph_assets::SparseEmojiSource::new(archive));
        atlas.set_emoji_source(Some(sparse));

        let heart = Label::new(
            "\u{2764}\u{FE0F}",
            Vec2::ZERO,
            LabelHeight::World(1.0),
            [1.0; 4],
            1.0,
        );
        let mut g_after_ref = Vec::new();
        pack_label_glyphs(metrics, &mut atlas, neon, &heart, 16.0, |g| {
            g_after_ref.push(g);
        });
        let mut g_after_cached = Vec::new();
        pack_label_glyphs_cached(metrics, &mut atlas, &mut cache, neon, &heart, 16.0, |g| {
            g_after_cached.push(g);
        });
        assert_eq!(
            cache.len(),
            1,
            "emoji-source change must clear stale entries"
        );
        assert_eq!(g_after_cached, g_after_ref);
        assert_eq!(g_after_cached[0].span_cols, 2);

        // Swapping to a brand-new FontAtlas instance invalidates automatically too.
        let mut fresh_atlas = FontAtlas::load(&specs).expect("load fresh font chain");
        let fresh_neon = fresh_atlas
            .family_id(glyph_font::MONASPACE_NEON_FAMILY)
            .unwrap_or_else(|| fresh_atlas.default_family());
        let mut g_fresh_ref = Vec::new();
        pack_label_glyphs(metrics, &mut fresh_atlas, fresh_neon, &heart, 16.0, |g| {
            g_fresh_ref.push(g);
        });
        let mut g_fresh_cached = Vec::new();
        pack_label_glyphs_cached(
            metrics,
            &mut fresh_atlas,
            &mut cache,
            fresh_neon,
            &heart,
            16.0,
            |g| g_fresh_cached.push(g),
        );
        assert_eq!(cache.len(), 1);
        assert_eq!(g_fresh_cached, g_fresh_ref);

        // Bounded capacity prevents unbounded growth on dynamic labels.
        let mut small = LabelShapeCache::new(4);
        for i in 0..10 {
            let s = format!("dynamic-label-{i}");
            let _ = measure_label_width_cached(
                metrics,
                &mut fresh_atlas,
                &mut small,
                fresh_neon,
                &s,
                1.0,
            );
            assert!(small.len() <= 4);
        }
    }
}
