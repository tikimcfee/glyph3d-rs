//! Validate the wall's WGSL shaders under `shaders/` with naga — the exact
//! compiler wgpu 30 bundles — so a broken shader fails `cargo test` instead of
//! the next render.
//!
//! This test READS the shaders; it must never modify them.

use std::path::{Path, PathBuf};

fn shaders_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("shaders")
}

/// Every `.wgsl` file under `shaders/`, sorted for a stable failure order.
fn shader_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(shaders_dir())
        .expect("shaders/ must exist")
        .map(|e| e.expect("read_dir entry").path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "wgsl"))
        .collect();
    files.sort();
    files
}

#[test]
fn wall_wgsl_shaders_parse_and_validate() {
    let files = shader_files();
    let names: Vec<String> = files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        ["wall_cells.wgsl", "wall_paper.wgsl", "wall_shapes.wgsl"],
        "wall shader file set changed — update the test's expected list"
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
                    if name == "WallFrameUniform" {
                        assert_eq!(
                            span, 224,
                            "WallFrameUniform WGSL struct size must match wall_render::renderer WallFrameUniform (224 B)"
                        );
                    }
                    if name == "TerminalUniform" {
                        assert_eq!(
                            span, 80,
                            "TerminalUniform WGSL struct size must match wall_render::renderer TerminalUniform (80 B)"
                        );
                    }
                    if name == "CellGpu" {
                        assert_eq!(
                            span, 16,
                            "CellGpu WGSL struct size must match wall_render::cell CellGpu (16 B)"
                        );
                    }
                    if name == "LabelGlyphGpu" {
                        assert_eq!(
                            span, 48,
                            "LabelGlyphGpu WGSL struct size must match wall_render::labels LabelGlyphGpu (48 B)"
                        );
                    }
                    if name == "WallPaperUniform" {
                        assert_eq!(
                            span, 80,
                            "WallPaperUniform WGSL struct size must match wall_render::paper WallPaperUniform (80 B)"
                        );
                    }
                    if name == "ShapeFrameUniform" {
                        assert_eq!(
                            span, 80,
                            "ShapeFrameUniform WGSL struct size must match wall_render::shapes ShapeFrameUniform (80 B)"
                        );
                    }
                    if name == "ShapeGpu" {
                        assert_eq!(
                            span, 80,
                            "ShapeGpu WGSL struct size must match wall_render::shapes ShapeGpu (80 B)"
                        );
                    }
                }
            }
        }
    }
}
