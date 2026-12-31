//! `glyph-compose` — multi-output, 3D-by-default `wgpu` compositor.
//!
//! - [`camera`]: [`StageCamera`], pixel-exact ortho and reverse-Z perspective, picking rays.
//! - [`frame`]: [`ComposeFrame`], what one output draws (window slabs, HUD layers, drag hint).
//! - [`batch`]: plain GPU records and builders (draw uniforms, SDF shapes, Slug cells/text).
//! - [`fonts`]: font discovery for the shared `glyph-font` atlas.
//! - [`shaders`]: the stage shaders (`stage_shapes.wgsl`, `stage_quad.wgsl`,
//!   `stage_cells_cached.wgsl`), plus the re-exported unified `glyph_field_derived.wgsl`.
//! - `renderer` (feature `wgpu`): [`StageCompositor`], the GPU backend.

#![recursion_limit = "256"]

pub mod batch;
pub mod camera;
pub mod damage;
pub mod fonts;
pub mod frame;
#[cfg(feature = "wgpu")]
pub(crate) mod gpu_import;
#[cfg(feature = "wgpu")]
pub mod renderer;
pub mod shaped_emit;
pub mod shaped_measure;

/// The stage shaders, embedded (validated with `naga` in this crate's tests).
pub mod shaders {
    /// Instanced 3D SDF rounded/bordered rects and hard terminal fill rects.
    pub const STAGE_SHAPES_WGSL: &str = include_str!("../shaders/stage_shapes.wgsl");
    /// 3D textured window slab with `expect_px` top-left resize anchoring.
    pub const STAGE_QUAD_WGSL: &str = include_str!("../shaders/stage_quad.wgsl");
    /// 2-plane NV12 (`R8Unorm` Y + `Rg8Unorm` UV) BT.709 textured window slab.
    pub const STAGE_QUAD_NV12_WGSL: &str = include_str!("../shaders/stage_quad_nv12.wgsl");
    /// Fast 1-sample cached-glyph shader sampling the Slug-baked `R8Unorm` coverage atlas.
    pub const STAGE_CELLS_CACHED_WGSL: &str = include_str!("../shaders/stage_cells_cached.wgsl");
    /// Dual-Kawase blur + Rec.709 desaturate + dim post-pass shader for unfocused tiled panes.
    pub const STAGE_UNFOCUSED_FX_WGSL: &str = include_str!("../shaders/stage_unfocused_fx.wgsl");
    /// Unified 4×4 banded Slug, cell-sprite, and sparse colour-emoji glyph-field shader.
    pub use glyph_field_derived::GLYPH_FIELD_DERIVED_WGSL;

    #[cfg(test)]
    mod tests {
        fn validate(name: &str, src: &str) {
            let module = naga::front::wgsl::parse_str(src)
                .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(src)));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::empty(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(src)));
            for entry in &module.entry_points {
                assert!(!entry.name.is_empty());
            }
        }

        fn entry_points(src: &str) -> Vec<String> {
            let module = naga::front::wgsl::parse_str(src).expect("parses");
            module.entry_points.iter().map(|e| e.name.clone()).collect()
        }

        #[test]
        fn stage_shapes_wgsl_validates() {
            validate("stage_shapes.wgsl", super::STAGE_SHAPES_WGSL);
            assert_eq!(
                entry_points(super::STAGE_SHAPES_WGSL),
                ["vs_shape", "fs_shape"]
            );
        }

        #[test]
        fn stage_quad_wgsl_validates() {
            validate("stage_quad.wgsl", super::STAGE_QUAD_WGSL);
            assert_eq!(entry_points(super::STAGE_QUAD_WGSL), ["vs_quad", "fs_quad"]);
        }

        #[test]
        fn stage_quad_nv12_wgsl_validates() {
            validate("stage_quad_nv12.wgsl", super::STAGE_QUAD_NV12_WGSL);
            assert_eq!(
                entry_points(super::STAGE_QUAD_NV12_WGSL),
                ["vs_quad_nv12", "fs_quad_nv12"]
            );
        }

        #[test]
        fn unified_glyph_field_wgsl_validates() {
            validate("glyph_field_derived.wgsl", super::GLYPH_FIELD_DERIVED_WGSL);
            assert_eq!(
                entry_points(super::GLYPH_FIELD_DERIVED_WGSL),
                ["vs_main", "fs_main"]
            );
        }

        #[test]
        fn stage_cells_cached_wgsl_validates() {
            validate("stage_cells_cached.wgsl", super::STAGE_CELLS_CACHED_WGSL);
            assert_eq!(
                entry_points(super::STAGE_CELLS_CACHED_WGSL),
                ["vs_cell_cached", "fs_cell_cached"]
            );
        }

        #[test]
        fn stage_unfocused_fx_wgsl_validates() {
            validate("stage_unfocused_fx.wgsl", super::STAGE_UNFOCUSED_FX_WGSL);
            assert_eq!(
                entry_points(super::STAGE_UNFOCUSED_FX_WGSL),
                [
                    "vs_fullscreen",
                    "fs_kawase_down",
                    "fs_kawase_up",
                    "fs_composite",
                ]
            );
        }

        /// All three `Draw`-based stage shaders share one `Draw` uniform layout: a drift in one
        /// breaks the others' dynamic-offset slot silently, so hold the field list equal.
        #[test]
        fn draw_uniform_struct_is_identical_across_shaders() {
            fn fields(src: &str) -> Vec<&str> {
                let start = src.find("struct Draw {").expect("Draw struct");
                let end = start + src[start..].find("};").expect("struct end");
                src[start..end]
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.starts_with("//") && !l.is_empty())
                    .collect::<Vec<_>>()
            }
            let shapes = fields(super::STAGE_SHAPES_WGSL);
            assert_eq!(shapes.len(), 8, "{shapes:?}");
            assert_eq!(shapes, fields(super::STAGE_QUAD_WGSL));
            assert_eq!(shapes, fields(super::STAGE_QUAD_NV12_WGSL));
            assert_eq!(shapes, fields(super::STAGE_CELLS_CACHED_WGSL));
            // Pin Rust-side field offsets to match WGSL struct Draw.
            use crate::batch::DrawUniform;
            assert_eq!(std::mem::offset_of!(DrawUniform, view_proj), 0);
            assert_eq!(std::mem::offset_of!(DrawUniform, model), 64);
            assert_eq!(std::mem::offset_of!(DrawUniform, clip_box), 128);
            assert_eq!(std::mem::offset_of!(DrawUniform, rect), 192);
            assert_eq!(std::mem::offset_of!(DrawUniform, aux), 208);
            assert_eq!(std::mem::offset_of!(DrawUniform, color), 224);
            assert_eq!(std::mem::offset_of!(DrawUniform, params), 240);
            // Pin `EmojiAtlasParams` layout to match WGSL `struct EmojiAtlasParams`.
            use glyph_text::EmojiAtlasParams;
            assert_eq!(std::mem::size_of::<EmojiAtlasParams>(), 32);
            assert_eq!(std::mem::offset_of!(EmojiAtlasParams, cell_size), 0);
            assert_eq!(std::mem::offset_of!(EmojiAtlasParams, cols), 8);
            assert_eq!(std::mem::offset_of!(EmojiAtlasParams, rows), 12);
            assert_eq!(std::mem::offset_of!(EmojiAtlasParams, layer_size), 16);
            assert_eq!(std::mem::offset_of!(EmojiAtlasParams, layers), 24);
            assert_eq!(std::mem::offset_of!(EmojiAtlasParams, mip_levels), 28);
        }

        /// `MODE_HAZARD` in `stage_shapes.wgsl` mixes raw sRGB `in.fill`/`in.border` with dynamic
        /// alphas before calling `premul_out` in `fs_shape`. `vs_shape` must skip `premul_out` on
        /// the hazard branch (avoiding double sRGB EOTF) while hoisting it for rect/grid modes.
        #[test]
        fn stage_shapes_hazard_mode_avoids_double_premul() {
            fn count_calls(block: &naga::Block, target: naga::Handle<naga::Function>) -> usize {
                let mut total = 0;
                for stmt in block.iter() {
                    match stmt {
                        naga::Statement::Call { function, .. } if *function == target => {
                            total += 1;
                        }
                        naga::Statement::Block(inner) => total += count_calls(inner, target),
                        naga::Statement::If { accept, reject, .. } => {
                            total += count_calls(accept, target) + count_calls(reject, target);
                        }
                        naga::Statement::Switch { cases, .. } => {
                            for c in cases {
                                total += count_calls(&c.body, target);
                            }
                        }
                        naga::Statement::Loop {
                            body, continuing, ..
                        } => {
                            total += count_calls(body, target) + count_calls(continuing, target);
                        }
                        _ => {}
                    }
                }
                total
            }

            let module = naga::front::wgsl::parse_str(super::STAGE_SHAPES_WGSL).expect("parses");
            let premul = module
                .functions
                .iter()
                .find_map(|(h, f)| (f.name.as_deref() == Some("premul_out")).then_some(h))
                .expect("premul_out helper exists");
            let vs = module
                .entry_points
                .iter()
                .find(|e| e.name == "vs_shape")
                .expect("vs_shape entry point");
            let fs = module
                .entry_points
                .iter()
                .find(|e| e.name == "fs_shape")
                .expect("fs_shape entry point");

            let vs_top_level_calls = vs
                .function
                .body
                .iter()
                .filter(
                    |s| matches!(s, naga::Statement::Call { function, .. } if *function == premul),
                )
                .count();
            assert_eq!(
                vs_top_level_calls, 0,
                "vs_shape must not call premul_out unconditionally (MODE_HAZARD expects raw sRGB)"
            );
            let vs_has_guarded_hoist = vs.function.body.iter().any(|s| match s {
                naga::Statement::If { accept, reject, .. } => {
                    count_calls(accept, premul) == 0 && count_calls(reject, premul) == 2
                }
                _ => false,
            });
            assert!(
                vs_has_guarded_hoist,
                "vs_shape must hoist premul_out for fill/border only outside MODE_HAZARD"
            );

            let fs_top_level_calls = fs
                .function
                .body
                .iter()
                .filter(
                    |s| matches!(s, naga::Statement::Call { function, .. } if *function == premul),
                )
                .count();
            assert_eq!(
                fs_top_level_calls, 0,
                "fs_shape rect path must use vertex-hoisted fill/border instead of calling premul_out"
            );
            assert!(
                count_calls(&fs.function.body, premul) > 0,
                "fs_shape MODE_HAZARD branch must apply premul_out once"
            );
        }
    }
}

pub use batch::{CellInstance, DrawUniform, ShapeInstance, StageFont, StageFontMetrics};
pub use camera::{StageCamera, DEFAULT_Z_MAX, DEFAULT_Z_MIN};
pub use damage::{
    DamageRect, DamageTracker, LayerDamageInput, WindowDamageInput, DEFAULT_MAX_DAMAGE_RECTS,
};
pub use frame::{
    snap_row_span_to_wide, CellSelection, ComposeFrame, CursorTrailDraw, GlyphRenderMode,
    HudLayerDraw, RowSelection, SurfaceOverlay, WindowContent, WindowDraw, WorldEmptySlot,
};
#[cfg(feature = "wgpu")]
pub use renderer::{
    ComposeStats, GpuMemoryStats, Nv12ColorRange, SceneDrawSlot, SceneDump, ShaderReloadReport,
    StageBatchPass, StageCompositor, StageTarget, TextureEncoding, ATLAS_MAX_ROWS,
    ATLAS_REBUILD_MIN_INTERVAL, OFFSCREEN_FORMAT, STAGE_DEPTH_FORMAT,
};
pub use shaped_emit::{
    emit_shaped_line_slots, emit_shaped_line_slots_colored, pack_srgb_rgba8, ShapedLineItemSpec,
};
pub use shaped_measure::{ShapedFamilyMap, ShapedTextMeasure};
