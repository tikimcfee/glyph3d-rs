//! Stage H (Phase 1): validate every hand-written WGSL shader under
//! `src/shaders/` with naga — the exact compiler wgpu 30 bundles — so a broken
//! shader fails `cargo test` instead of the next render.
//!
//! This test READS the shaders; it must never modify them (fence 3).

use std::path::{Path, PathBuf};

fn shaders_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/shaders")
}

/// Every `.wgsl` file under `src/shaders/`, sorted for a stable failure order.
fn shader_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(shaders_dir())
        .expect("src/shaders/ must exist")
        .map(|e| e.expect("read_dir entry").path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "wgsl"))
        .collect();
    files.sort();
    files
}

#[test]
fn all_wgsl_shaders_parse_and_validate() {
    let files = shader_files();
    // The known shader set — if a shader is added/removed, update this list so
    // the test can't silently pass over a file it never checked.
    let names: Vec<String> = files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        // Stage L (L3): composite.wgsl added — the one new shader fence 2
        // sanctions for the pooled-target composite. 2026-10: glyph_field.wgsl
        // moved byte-identically into crates/glyph-field-instanced/shaders
        // (the Instanced field mode owns it; that crate's tests/wgsl.rs
        // validates it and pins its own set).
        // 2026-10-09: environment.wgsl, the ground/sky pass (off by default).
        // 2026-10-10: library_regions.wgsl, the library's bounding regions
        // (glyph_scene/regions.rs). library_faces.wgsl (2026-10-10, the page
        // faces' compute pass) and library_regions.wgsl's compute half were
        // retired 2026-10-26: the host composes both now.
        [
            "composite.wgsl",
            "cull.wgsl",
            "environment.wgsl",
            "library_regions.wgsl",
            "mesh.wgsl",
            "quad_field.wgsl",
            "wall_cells.wgsl",
            "wall_paper.wgsl",
            "wall_shapes.wgsl",
            "wall_ui_composite.wgsl"
        ],
        "shader file set changed — update the test's expected list"
    );

    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    for path in &files {
        let src = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let module = naga::front::wgsl::parse_str(&src)
            .unwrap_or_else(|e| panic!("WGSL parse error in {}:\n{e}", path.display()));
        validator
            .validate(&module)
            .unwrap_or_else(|e| panic!("WGSL validation error in {}:\n{e}", path.display()));
        for (_, ty) in module.types.iter() {
            if let naga::TypeInner::Struct { span, .. } = ty.inner {
                if let Some(ref name) = ty.name {
                    if name == "Env" {
                        assert_eq!(
                            span, 304,
                            "Env WGSL struct size must match environment.rs EnvUniform (304 B)"
                        );
                    }
                    if name == "BackdropInst" {
                        assert_eq!(
                            span, 48,
                            "BackdropInst WGSL struct size must match Rust 48-byte layout"
                        );
                    }
                    if name == "RegionParams" {
                        assert_eq!(span, 32, "RegionParams WGSL struct size must match regions.rs RegionParamsGpu (32 B)");
                    }
                    if name == "WallFrameUniform" {
                        assert_eq!(span, 224, "WallFrameUniform WGSL struct size must match wall::renderer WallFrameUniform (224 B)");
                    }
                    if name == "TerminalUniform" {
                        assert_eq!(span, 80, "TerminalUniform WGSL struct size must match wall::renderer TerminalUniform (80 B)");
                    }
                    if name == "CellGpu" {
                        assert_eq!(
                            span, 16,
                            "CellGpu WGSL struct size must match wall::cell CellGpu (16 B)"
                        );
                    }
                    if name == "LabelGlyphGpu" {
                        assert_eq!(span, 48, "LabelGlyphGpu WGSL struct size must match wall::labels LabelGlyphGpu (48 B)");
                    }
                    if name == "WallPaperUniform" {
                        assert_eq!(span, 80, "WallPaperUniform WGSL struct size must match wall::paper WallPaperUniform (80 B)");
                    }
                    if name == "ShapeFrameUniform" {
                        assert_eq!(span, 80, "ShapeFrameUniform WGSL struct size must match wall::shapes ShapeFrameUniform (80 B)");
                    }
                    if name == "ShapeGpu" {
                        assert_eq!(
                            span, 80,
                            "ShapeGpu WGSL struct size must match wall::shapes ShapeGpu (80 B)"
                        );
                    }
                }
            }
        }
    }
}
