//! `glyph-compose` — multi-output, 3D-by-default `wgpu` compositor.
//!
//! - [`camera`]: [`StageCamera`], pixel-exact ortho and reverse-Z perspective, picking rays.
//! - [`frame`]: [`ComposeFrame`], what one output draws (window slabs, HUD layers, drag hint).
//! - [`batch`]: plain GPU records and builders (draw uniforms, SDF shapes, Slug cells/text).
//! - [`fonts`]: font discovery for the shared `glyph-font` atlas.
//! - [`shaders`]: the three stage shaders, embedded.
//! - `renderer` (feature `wgpu`): [`StageCompositor`], the GPU backend.

pub mod batch;
pub mod camera;
pub mod fonts;
pub mod frame;
#[cfg(feature = "wgpu")]
pub(crate) mod gpu_import;
#[cfg(feature = "wgpu")]
pub mod renderer;

/// The stage shaders, embedded (validated with `naga` in this crate's tests).
pub mod shaders {
    /// Instanced 3D SDF rounded/bordered rects (in-world chrome and screen-space HUD).
    pub const STAGE_SHAPES_WGSL: &str = include_str!("../shaders/stage_shapes.wgsl");
    /// 3D textured window slab with `expect_px` top-left resize anchoring.
    pub const STAGE_QUAD_WGSL: &str = include_str!("../shaders/stage_quad.wgsl");
    /// 3D Slug text and terminal cells from `glyph-font`'s atlas.
    pub const STAGE_CELLS_WGSL: &str = include_str!("../shaders/stage_cells.wgsl");
    /// Fast 1-sample cached-glyph and fill shader sampling the Slug-baked `R8Unorm` coverage atlas.
    pub const STAGE_CELLS_CACHED_WGSL: &str = include_str!("../shaders/stage_cells_cached.wgsl");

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
        fn stage_cells_wgsl_validates() {
            validate("stage_cells.wgsl", super::STAGE_CELLS_WGSL);
            assert_eq!(
                entry_points(super::STAGE_CELLS_WGSL),
                ["vs_cell", "fs_cell"]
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

        /// The three shaders share one `Draw` uniform layout: a drift in one breaks the others'
        /// dynamic-offset slot silently, so hold the field list equal.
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
            assert_eq!(shapes, fields(super::STAGE_CELLS_WGSL));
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
        }
    }
}

pub use batch::{CellInstance, DrawUniform, ShapeInstance, StageFont};
pub use camera::{StageCamera, DEFAULT_Z_MAX, DEFAULT_Z_MIN};
pub use frame::{
    ComposeFrame, GlyphRenderMode, HudLayerDraw, SurfaceOverlay, WindowContent, WindowDraw,
};
#[cfg(feature = "wgpu")]
pub use renderer::{
    ComposeStats, GpuMemoryStats, SceneDrawSlot, SceneDump, ShaderReloadReport, StageCompositor,
    StageTarget, TextureEncoding, OFFSCREEN_FORMAT, STAGE_DEPTH_FORMAT,
};
