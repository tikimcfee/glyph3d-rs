//! CPU-side WGSL hot-reload gate: `naga` parse + validation, then the stage ABI contract.
//!
//! [`check_stage_wgsl`] runs before anything touches the GPU device, so a typo or a drifted
//! `Draw` struct is refused with a readable message and the live pipelines are never at risk.
//! What it holds for every stage shader:
//!
//! - the kind's two entry points exist with the right stages (`vs_shape`/`fs_shape`,
//!   `vs_quad`/`fs_quad`, `vs_cell`/`fs_cell`);
//! - `@group(0) @binding(0)` is a uniform whose laid-out size is exactly
//!   [`DRAW_UNIFORM_SIZE`] (the dynamic-offset slot every draw writes);
//! - `Quad`: `@group(1)` holds a filterable float 2D texture at `0` and a filtering sampler at `1`;
//!   `Cells`: `@group(1)` holds two `u32` 2D textures at `0`/`1` (`glyphmap`, `curves`), a
//!   filterable float 2D-array texture at `2` (`emoji_tex`), a filtering sampler at `3`
//!   (`emoji_samp`), and a 32-byte `EmojiAtlasParams` uniform at `4`;
//! - no other resource binding exists (the bind group layouts are fixed).
//!
//! Vertex inputs are left to `wgpu`'s pipeline validation, which the renderer runs inside an
//! error scope (see `StageCompositor::reload_shader`).

use glyph_port::StageShaderKind;
use glyph_text::EmojiAtlasParams;

use crate::batch::DRAW_UNIFORM_SIZE;

/// Size in bytes of `EmojiAtlasParams` at `@group(1) @binding(4)` of `stage_cells.wgsl`.
const EMOJI_ATLAS_PARAMS_SIZE: u64 = std::mem::size_of::<EmojiAtlasParams>() as u64;

/// The `(vertex, fragment)` entry points each stage shader must export.
pub(super) const fn entry_points(kind: StageShaderKind) -> (&'static str, &'static str) {
    match kind {
        StageShaderKind::Shapes => ("vs_shape", "fs_shape"),
        StageShaderKind::Quad => ("vs_quad", "fs_quad"),
        StageShaderKind::Cells => ("vs_cell", "fs_cell"),
    }
}

/// What a resource binding must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    DrawUniform,
    EmojiAtlasParamsUniform,
    FloatTexture2d,
    FloatTexture2dArray,
    UintTexture2d,
    FilteringSampler,
}

fn expected_bindings(kind: StageShaderKind) -> &'static [((u32, u32), Expect)] {
    match kind {
        StageShaderKind::Shapes => &[((0, 0), Expect::DrawUniform)],
        StageShaderKind::Quad => &[
            ((0, 0), Expect::DrawUniform),
            ((1, 0), Expect::FloatTexture2d),
            ((1, 1), Expect::FilteringSampler),
        ],
        StageShaderKind::Cells => &[
            ((0, 0), Expect::DrawUniform),
            ((1, 0), Expect::UintTexture2d),
            ((1, 1), Expect::UintTexture2d),
            ((1, 2), Expect::FloatTexture2dArray),
            ((1, 3), Expect::FilteringSampler),
            ((1, 4), Expect::EmojiAtlasParamsUniform),
        ],
    }
}

/// Parse, validate and ABI-check `src` as the `kind` stage shader.
///
/// # Errors
/// A formatted message naming the shader file and what is wrong (WGSL syntax/type errors are
/// rendered with their source span).
pub(super) fn check_stage_wgsl(kind: StageShaderKind, src: &str) -> Result<(), String> {
    let name = kind.file_name();
    let module = naga::front::wgsl::parse_str(src)
        .map_err(|e| format!("{name}: WGSL parse error:\n{}", e.emit_to_string(src)))?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|e| format!("{name}: WGSL validation error:\n{}", e.emit_to_string(src)))?;
    check_abi(kind, &module).map_err(|e| format!("{name}: stage ABI mismatch: {e}"))
}

fn check_abi(kind: StageShaderKind, module: &naga::Module) -> Result<(), String> {
    let (vs, fs) = entry_points(kind);
    for (want, stage) in [
        (vs, naga::ShaderStage::Vertex),
        (fs, naga::ShaderStage::Fragment),
    ] {
        match module.entry_points.iter().find(|e| e.name == want) {
            Some(e) if e.stage == stage => {}
            Some(e) => {
                return Err(format!(
                    "entry point `{want}` is a {:?} shader, expected {stage:?}",
                    e.stage
                ))
            }
            None => return Err(format!("missing entry point `{want}` ({stage:?})")),
        }
    }

    let mut layouter = naga::proc::Layouter::default();
    layouter
        .update(module.to_ctx())
        .map_err(|e| format!("type layout failed: {e}"))?;

    let expected = expected_bindings(kind);
    let mut seen = Vec::with_capacity(expected.len());
    for (_, var) in module.global_variables.iter() {
        let Some(binding) = &var.binding else {
            continue;
        };
        let at = (binding.group, binding.binding);
        let label = format!("@group({}) @binding({})", at.0, at.1);
        let Some((_, want)) = expected.iter().find(|(b, _)| *b == at) else {
            return Err(format!(
                "unexpected resource at {label} (the stage bind group layouts are fixed)"
            ));
        };
        let inner = &module.types[var.ty].inner;
        let ok = match want {
            Expect::DrawUniform => {
                if var.space != naga::AddressSpace::Uniform {
                    return Err(format!("{label} must be a uniform buffer (struct Draw)"));
                }
                let size = u64::from(layouter[var.ty].size);
                if size != DRAW_UNIFORM_SIZE {
                    return Err(format!(
                        "{label} uniform is {size} bytes, the draw slot is {DRAW_UNIFORM_SIZE}"
                    ));
                }
                true
            }
            Expect::EmojiAtlasParamsUniform => {
                if var.space != naga::AddressSpace::Uniform {
                    return Err(format!(
                        "{label} must be a uniform buffer (struct EmojiAtlasParams)"
                    ));
                }
                let size = u64::from(layouter[var.ty].size);
                if size != EMOJI_ATLAS_PARAMS_SIZE {
                    return Err(format!(
                        "{label} uniform is {size} bytes, expected {EMOJI_ATLAS_PARAMS_SIZE}"
                    ));
                }
                true
            }
            Expect::FloatTexture2d | Expect::UintTexture2d => {
                let scalar = if *want == Expect::FloatTexture2d {
                    naga::ScalarKind::Float
                } else {
                    naga::ScalarKind::Uint
                };
                matches!(
                    inner,
                    naga::TypeInner::Image {
                        dim: naga::ImageDimension::D2,
                        arrayed: false,
                        class: naga::ImageClass::Sampled { kind, multi: false },
                    } if *kind == scalar
                )
            }
            Expect::FloatTexture2dArray => matches!(
                inner,
                naga::TypeInner::Image {
                    dim: naga::ImageDimension::D2,
                    arrayed: true,
                    class: naga::ImageClass::Sampled {
                        kind: naga::ScalarKind::Float,
                        multi: false,
                    },
                }
            ),
            Expect::FilteringSampler => {
                matches!(inner, naga::TypeInner::Sampler { comparison: false })
            }
        };
        if !ok {
            return Err(format!("{label} must be {want:?}, found {inner:?}"));
        }
        seen.push(at);
    }
    for (at, want) in expected {
        if !seen.contains(at) {
            return Err(format!(
                "missing {want:?} at @group({}) @binding({})",
                at.0, at.1
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shaders::{STAGE_CELLS_WGSL, STAGE_QUAD_WGSL, STAGE_SHAPES_WGSL};

    fn builtin(kind: StageShaderKind) -> &'static str {
        match kind {
            StageShaderKind::Shapes => STAGE_SHAPES_WGSL,
            StageShaderKind::Quad => STAGE_QUAD_WGSL,
            StageShaderKind::Cells => STAGE_CELLS_WGSL,
        }
    }

    #[test]
    fn builtin_shaders_pass_their_own_abi_check() {
        for kind in StageShaderKind::ALL {
            check_stage_wgsl(kind, builtin(kind)).unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        }
    }

    #[test]
    fn a_shader_checked_as_another_kind_is_refused() {
        let err = check_stage_wgsl(StageShaderKind::Quad, STAGE_SHAPES_WGSL).unwrap_err();
        assert!(err.contains("vs_quad"), "{err}");
        let err = check_stage_wgsl(StageShaderKind::Shapes, STAGE_CELLS_WGSL).unwrap_err();
        assert!(err.contains("vs_shape"), "{err}");
    }

    #[test]
    fn syntax_errors_are_refused_with_the_file_name() {
        let err = check_stage_wgsl(StageShaderKind::Shapes, "fn broken( {").unwrap_err();
        assert!(
            err.starts_with("stage_shapes.wgsl: WGSL parse error"),
            "{err}"
        );
    }

    #[test]
    fn a_resized_draw_uniform_is_refused() {
        // Drop the trailing `params` field: the struct shrinks to 240 bytes.
        let src = STAGE_SHAPES_WGSL.replace("    params: vec4<f32>,\n};", "};");
        let src = src.replace("draw.params", "draw.color");
        assert_ne!(src, STAGE_SHAPES_WGSL);
        let err = check_stage_wgsl(StageShaderKind::Shapes, &src).unwrap_err();
        assert!(err.contains("240 bytes"), "{err}");
    }

    #[test]
    fn swapped_entry_point_stage_and_extra_bindings_are_refused() {
        let src = STAGE_SHAPES_WGSL.replace("fn fs_shape", "fn fs_shape_old");
        let err = check_stage_wgsl(StageShaderKind::Shapes, &src).unwrap_err();
        assert!(err.contains("missing entry point `fs_shape`"), "{err}");

        let src = format!(
            "{STAGE_SHAPES_WGSL}\n@group(2) @binding(0) var<uniform> extra: vec4<f32>;\n\
             @fragment fn fs_extra() -> @location(0) vec4<f32> {{ return extra; }}\n"
        );
        let err = check_stage_wgsl(StageShaderKind::Shapes, &src).unwrap_err();
        assert!(err.contains("unexpected resource at @group(2)"), "{err}");

        let src =
            STAGE_CELLS_WGSL.replace("var curves: texture_2d<u32>", "var curves: texture_2d<f32>");
        // The shader body loads `u32`s from it, so naga itself refuses; either way it never reaches the GPU.
        assert!(check_stage_wgsl(StageShaderKind::Cells, &src).is_err());
    }

    #[test]
    fn cells_abi_checks_emoji_bindings_and_params_size() {
        // Resizing `EmojiAtlasParams` from 32 B to 24 B (dropping both trailing u32s so the
        // 8-byte struct alignment rounds to 24 instead of 32) must be refused.
        let resized = STAGE_CELLS_WGSL
            .replace("    layers: u32,\n    mip_levels: u32,\n};", "};")
            .replace("atlas_params.layers", "1u")
            .replace("atlas_params.mip_levels", "4u");
        assert_ne!(resized, STAGE_CELLS_WGSL);
        let err = check_stage_wgsl(StageShaderKind::Cells, &resized).unwrap_err();
        assert!(err.contains("24 bytes") && err.contains("32"), "{err}");

        // Wrong binding type at @group(1) @binding(2) (2D instead of 2D-array) must be refused.
        let wrong_tex = STAGE_CELLS_WGSL.replace(
            "@group(1) @binding(2) var emoji_tex: texture_2d_array<f32>;",
            "@group(1) @binding(2) var emoji_tex: texture_2d<f32>;",
        );
        assert!(check_stage_wgsl(StageShaderKind::Cells, &wrong_tex).is_err());

        // Dropping @group(1) @binding(2..=4) entirely (pre-emoji 2-binding cells shader) must be refused.
        let minimal_2_binding = r"
            struct Draw {
                view_proj: mat4x4<f32>,
                model: mat4x4<f32>,
                clip_box: mat4x4<f32>,
                rect: vec4<f32>,
                aux: vec4<f32>,
                color: vec4<f32>,
                params: vec4<f32>,
            };
            @group(0) @binding(0) var<uniform> draw: Draw;
            @group(1) @binding(0) var glyphmap: texture_2d<u32>;
            @group(1) @binding(1) var curves: texture_2d<u32>;
            @vertex fn vs_cell(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
                let m = textureLoad(glyphmap, vec2<i32>(i32(vi), 0), 0);
                let c = textureLoad(curves, vec2<i32>(i32(m.x), 0), 0);
                return draw.view_proj * vec4<f32>(f32(c.x), 0.0, 0.0, 1.0);
            }
            @fragment fn fs_cell() -> @location(0) vec4<f32> {
                return vec4<f32>(1.0);
            }
        ";
        let err = check_stage_wgsl(StageShaderKind::Cells, minimal_2_binding).unwrap_err();
        assert!(
            err.contains("missing") && err.contains("@group(1) @binding(2)"),
            "{err}"
        );
    }
}
