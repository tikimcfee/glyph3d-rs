//! CPU-side WGSL hot-reload gate: `naga` parse + validation, then the stage ABI contract.
//!
//! [`check_stage_wgsl`] runs before anything touches the GPU device, so a typo or a drifted
//! struct is refused with a readable message and the live pipelines are never at risk.
//! What it holds for every stage shader:
//!
//! - the kind's two entry points exist with the right stages (`vs_shape`/`fs_shape`,
//!   `vs_quad`/`fs_quad`, `vs_main`/`fs_main`);
//! - `Shapes` & `Quad`: `@group(0) @binding(0)` is a uniform whose laid-out size is exactly
//!   [`DRAW_UNIFORM_SIZE`] (the dynamic-offset slot every draw writes); `Quad` also binds a
//!   filterable float 2D texture at `(1, 0)` and a filtering sampler at `(1, 1)`;
//! - `Cells` (the unified 3-bind-group `glyph_field_derived.wgsl`):
//!   - `@group(0)`: `camera` (96 B uniform), `params` (`FieldParams` 48 B uniform),
//!     `groups` (read-only storage `array<vec4<f32>>`), `clip_boxes` (read-only storage
//!     `array<mat4x4<f32>>`);
//!   - `@group(1)` (`SharedGlyphAtlas`, 0 storage buffers): `glyphmap` (`texture_2d<u32>`),
//!     `curves` (`texture_2d<u32>`), `emoji_tex` (`texture_2d_array<f32>`),
//!     `emoji_samp` (filtering sampler), `atlas_params` (`EmojiAtlasParams` 32 B uniform);
//!   - `@group(2)`: `instances` (read-only storage `array<DerivedSlot>`, 20 B stride),
//!     `item_table` (read-only storage `array<ItemParamsGpu>`, 80 B stride),
//!     `group_overrides` (read-only storage `array<u32>`, 4 B stride);
//! - no other resource binding exists (the bind group layouts are fixed).
//!
//! Vertex inputs are left to `wgpu`'s pipeline validation, which the renderer runs inside an
//! error scope (see `StageCompositor::reload_shader`).

use glyph_field::{FieldParams, ItemParamsGpu};
use glyph_field_derived::DerivedSlot;
use glyph_port::StageShaderKind;
use glyph_text::EmojiAtlasParams;

use crate::batch::{FieldCameraUniform, DRAW_UNIFORM_SIZE};

const FIELD_CAMERA_SIZE: u64 = std::mem::size_of::<FieldCameraUniform>() as u64;
const FIELD_PARAMS_SIZE: u64 = std::mem::size_of::<FieldParams>() as u64;
const EMOJI_ATLAS_PARAMS_SIZE: u64 = std::mem::size_of::<EmojiAtlasParams>() as u64;
const DERIVED_SLOT_STRIDE: u32 = std::mem::size_of::<DerivedSlot>() as u32;
const ITEM_PARAMS_STRIDE: u32 = std::mem::size_of::<ItemParamsGpu>() as u32;

/// The `(vertex, fragment)` entry points each stage shader must export.
pub(super) const fn entry_points(kind: StageShaderKind) -> (&'static str, &'static str) {
    match kind {
        StageShaderKind::Shapes => ("vs_shape", "fs_shape"),
        StageShaderKind::Quad => ("vs_quad", "fs_quad"),
        StageShaderKind::Cells => ("vs_main", "fs_main"),
    }
}

/// What a resource binding must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    UniformBytes { label: &'static str, bytes: u64 },
    StorageReadArray { label: &'static str, stride: u32 },
    FloatTexture2d,
    FloatTexture2dArray,
    UintTexture2d,
    FilteringSampler,
}

const EXPECT_DRAW_UNIFORM: Expect = Expect::UniformBytes {
    label: "struct Draw",
    bytes: DRAW_UNIFORM_SIZE,
};

fn expected_bindings(kind: StageShaderKind) -> &'static [((u32, u32), Expect)] {
    match kind {
        StageShaderKind::Shapes => &[((0, 0), EXPECT_DRAW_UNIFORM)],
        StageShaderKind::Quad => &[
            ((0, 0), EXPECT_DRAW_UNIFORM),
            ((1, 0), Expect::FloatTexture2d),
            ((1, 1), Expect::FilteringSampler),
        ],
        StageShaderKind::Cells => &[
            (
                (0, 0),
                Expect::UniformBytes {
                    label: "struct Camera",
                    bytes: FIELD_CAMERA_SIZE,
                },
            ),
            (
                (0, 1),
                Expect::UniformBytes {
                    label: "struct FieldParams",
                    bytes: FIELD_PARAMS_SIZE,
                },
            ),
            (
                (0, 2),
                Expect::StorageReadArray {
                    label: "groups (vec4<f32>[])",
                    stride: 16,
                },
            ),
            (
                (0, 3),
                Expect::StorageReadArray {
                    label: "clip_boxes (mat4x4<f32>[])",
                    stride: 64,
                },
            ),
            ((1, 0), Expect::UintTexture2d),
            ((1, 1), Expect::UintTexture2d),
            ((1, 2), Expect::FloatTexture2dArray),
            ((1, 3), Expect::FilteringSampler),
            (
                (1, 4),
                Expect::UniformBytes {
                    label: "struct EmojiAtlasParams",
                    bytes: EMOJI_ATLAS_PARAMS_SIZE,
                },
            ),
            (
                (2, 0),
                Expect::StorageReadArray {
                    label: "instances (DerivedSlot[])",
                    stride: DERIVED_SLOT_STRIDE,
                },
            ),
            (
                (2, 1),
                Expect::StorageReadArray {
                    label: "item_table (ItemParamsGpu[])",
                    stride: ITEM_PARAMS_STRIDE,
                },
            ),
            (
                (2, 2),
                Expect::StorageReadArray {
                    label: "group_overrides (u32[])",
                    stride: 4,
                },
            ),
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
        let ok = match *want {
            Expect::UniformBytes {
                label: struct_label,
                bytes,
            } => {
                if var.space != naga::AddressSpace::Uniform {
                    return Err(format!("{label} must be a uniform buffer ({struct_label})"));
                }
                let size = u64::from(layouter[var.ty].size);
                if size != bytes {
                    return Err(format!(
                        "{label} uniform is {size} bytes, expected {bytes} ({struct_label})"
                    ));
                }
                true
            }
            Expect::StorageReadArray {
                label: arr_label,
                stride: want_stride,
            } => {
                if !matches!(
                    var.space,
                    naga::AddressSpace::Storage { access } if access == naga::StorageAccess::LOAD
                ) {
                    return Err(format!(
                        "{label} must be a read-only storage buffer ({arr_label})"
                    ));
                }
                match inner {
                    naga::TypeInner::Array {
                        size: naga::ArraySize::Dynamic,
                        stride,
                        ..
                    } => {
                        if *stride != want_stride {
                            return Err(format!(
                                "{label} storage array stride is {stride} bytes, expected {want_stride} ({arr_label})"
                            ));
                        }
                        true
                    }
                    _ => false,
                }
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
    use crate::shaders::{GLYPH_FIELD_DERIVED_WGSL, STAGE_QUAD_WGSL, STAGE_SHAPES_WGSL};

    fn builtin(kind: StageShaderKind) -> &'static str {
        match kind {
            StageShaderKind::Shapes => STAGE_SHAPES_WGSL,
            StageShaderKind::Quad => STAGE_QUAD_WGSL,
            StageShaderKind::Cells => GLYPH_FIELD_DERIVED_WGSL,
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
        let err = check_stage_wgsl(StageShaderKind::Shapes, GLYPH_FIELD_DERIVED_WGSL).unwrap_err();
        assert!(err.contains("vs_shape"), "{err}");
        let err = check_stage_wgsl(StageShaderKind::Cells, STAGE_SHAPES_WGSL).unwrap_err();
        assert!(err.contains("vs_main"), "{err}");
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

        let src = GLYPH_FIELD_DERIVED_WGSL
            .replace("var curves: texture_2d<u32>", "var curves: texture_2d<f32>");
        assert!(check_stage_wgsl(StageShaderKind::Cells, &src).is_err());
    }

    #[test]
    fn cells_abi_checks_unified_three_bind_groups_and_struct_sizes() {
        // Resizing `EmojiAtlasParams` from 32 B to 24 B must be refused.
        let resized = GLYPH_FIELD_DERIVED_WGSL
            .replace("    layers: u32,\n    mip_levels: u32,\n};", "};")
            .replace("atlas_params.layers", "1u");
        assert_ne!(resized, GLYPH_FIELD_DERIVED_WGSL);
        let err = check_stage_wgsl(StageShaderKind::Cells, &resized).unwrap_err();
        assert!(err.contains("24 bytes") && err.contains("32"), "{err}");

        // Resizing `DerivedSlot` from 20 B to 24 B must be refused.
        let wide_slot = GLYPH_FIELD_DERIVED_WGSL.replace(
            "    item_and_group: u32,\n};",
            "    item_and_group: u32,\n    extra: u32,\n};",
        );
        assert_ne!(wide_slot, GLYPH_FIELD_DERIVED_WGSL);
        let err = check_stage_wgsl(StageShaderKind::Cells, &wide_slot).unwrap_err();
        assert!(err.contains("24 bytes") && err.contains("20"), "{err}");

        // Resizing `ItemParamsGpu` from 80 B to 76 B must be refused.
        let short_item = GLYPH_FIELD_DERIVED_WGSL.replace("    _pad0: u32,\n};", "};");
        assert_ne!(short_item, GLYPH_FIELD_DERIVED_WGSL);
        let err = check_stage_wgsl(StageShaderKind::Cells, &short_item).unwrap_err();
        assert!(err.contains("76 bytes") && err.contains("80"), "{err}");

        // Wrong binding type at @group(1) @binding(2) (2D instead of 2D-array) must be refused.
        let wrong_tex = GLYPH_FIELD_DERIVED_WGSL.replace(
            "@group(1) @binding(2) var emoji_tex: texture_2d_array<f32>;",
            "@group(1) @binding(2) var emoji_tex: texture_2d<f32>;",
        );
        assert!(check_stage_wgsl(StageShaderKind::Cells, &wrong_tex).is_err());

        // Missing @group(2) bindings must be refused.
        let missing_g2 = r"
            struct Camera {
                view_proj: mat4x4<f32>,
                eye: vec3<f32>,
                _pad0: f32,
                viewport: vec2<f32>,
                px_scale: f32,
                time: f32,
            };
            struct FieldParams {
                max_groups: u32,
                greek_mode: u32,
                flags: u32,
                _pad0: u32,
                dilate_px: f32,
                soften: f32,
                min_lo: f32,
                min_hi: f32,
                greek_onset_px: f32,
                text_gamma: f32,
                text_softness: f32,
                _pad1: u32,
            };
            struct EmojiAtlasParams {
                cell_size: vec2<u32>,
                cols: u32,
                rows: u32,
                layer_size: vec2<f32>,
                layers: u32,
                mip_levels: u32,
            };
            @group(0) @binding(0) var<uniform> camera: Camera;
            @group(0) @binding(1) var<uniform> params: FieldParams;
            @group(0) @binding(2) var<storage, read> groups: array<vec4<f32>>;
            @group(0) @binding(3) var<storage, read> clip_boxes: array<mat4x4<f32>>;
            @group(1) @binding(0) var glyphmap: texture_2d<u32>;
            @group(1) @binding(1) var curves: texture_2d<u32>;
            @group(1) @binding(2) var emoji_tex: texture_2d_array<f32>;
            @group(1) @binding(3) var emoji_samp: sampler;
            @group(1) @binding(4) var<uniform> atlas_params: EmojiAtlasParams;
            @vertex fn vs_main(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
                let m = textureLoad(glyphmap, vec2<i32>(i32(vi), 0), 0);
                return camera.view_proj * vec4<f32>(groups[0].xyz + f32(m.x) + f32(params.max_groups) + f32(atlas_params.cols), 1.0);
            }
            @fragment fn fs_main() -> @location(0) vec4<f32> {
                let c = textureLoad(curves, vec2<i32>(0, 0), 0);
                let s = textureSample(emoji_tex, emoji_samp, vec2<f32>(0.5), 0);
                let u = clip_boxes[0] * vec4<f32>(1.0);
                return s + vec4<f32>(f32(c.x) * 0.0) + u * 0.0;
            }
        ";
        let err = check_stage_wgsl(StageShaderKind::Cells, missing_g2).unwrap_err();
        assert!(
            err.contains("missing") && err.contains("@group(2) @binding(0)"),
            "{err}"
        );
    }
}
