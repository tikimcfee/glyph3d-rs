//! Derive the GLES 3.1 zero-storage-buffer downlevel WGSL from the canonical
//! `glyph_field_derived.wgsl` by anchored substitution.
//!
//! Mobile GLES 3.1 adapters (e.g. mobile Adreno 509 / freedreno FD509)
//! expose `max_storage_buffers_per_shader_stage == 0`. Rather than maintaining a
//! second copy of the Slug coverage and placement shader, this transforms only
//! the buffer bindings and thin entry-point wrappers:
//! - `@group(0) @binding(2..3)` (`groups`, `clip_boxes`) + `@group(2)` (`instances`,
//!   `item_table`, `group_overrides`) become one 256 B dynamic uniform
//!   `@group(0) @binding(2) var<uniform> draw: GlesDrawUniform;`.
//! - `@group(1)` (`glyphmap`, `curves`, `emoji_tex`, `emoji_samp`, `atlas_params`)
//!   already has **zero** storage buffers and stays byte-for-byte identical.
//! - `vs_main` reads the exact same 20 B `DerivedSlot` bytes via
//!   `VertexStepMode::Instance` (`@location(0..4)`).
//! - 100% of `derive_yz`, `vs_glyph_core`, `compute_coverage_pair`, 4×4 banded
//!   Slug, `MODE_SPRITE`, `MODE_BITMAP`, Greeking, and sRGB/gamma math are shared
//!   verbatim.

struct Edit {
    what: &'static str,
    from: &'static str,
    to: &'static str,
}

/// Produce the GLES 3.1 zero-storage-buffer WGSL variant of `glyph_field_derived.wgsl`.
/// Panics if any anchor does not match exactly once (tested in `tests/wgsl.rs`).
pub fn gles_source(src: &str) -> String {
    let edits = [
        Edit {
            what: "@group(0) storage bindings replaced by 256 B GlesDrawUniform",
            from: "@group(0) @binding(2) var<storage, read> groups: array<vec4<f32>>;\n@group(0) @binding(3) var<storage, read> clip_boxes: array<mat4x4<f32>>;",
            to: "struct GlesDrawUniform {\n    group_cols: array<vec4<f32>, 6>,\n    item: ItemParamsGpu,\n    clip_box: mat4x4<f32>,\n    draw_meta: vec4<u32>,\n};\n\n@group(0) @binding(2) var<uniform> draw: GlesDrawUniform;",
        },
        Edit {
            what: "@group(2) storage bindings removed on GLES 3.1",
            from: "@group(2) @binding(0) var<storage, read> instances: array<DerivedSlot>;\n@group(2) @binding(1) var<storage, read> item_table: array<ItemParamsGpu>;\n@group(2) @binding(2) var<storage, read> group_overrides: array<u32>;",
            to: "// GLES 3.1 downlevel: DerivedSlot streams via VertexStepMode::Instance (slot 0), item/group via draw uniform.",
        },
        Edit {
            what: "desktop vs_main replaced by VertexStepMode::Instance vs_main",
            from: "@vertex\nfn vs_main(\n    @builtin(vertex_index) vi: u32,\n    @builtin(instance_index) ii: u32,\n) -> VsOut {\n    let inst = instances[ii];\n    let item_idx = inst.item_and_group & 0xFFFFFu;\n    let override_idx = inst.item_and_group >> 20u;\n    let item = item_table[item_idx];\n    var group_id = item.group;\n    if override_idx != 0u {\n        group_id = group_overrides[override_idx];\n    }\n    let group_valid = group_id < params.max_groups;\n    let grow = min(group_id, max(params.max_groups, 1u) - 1u);\n    let gbase = grow * GROUP_STRIDE;\n    let gpos = groups[gbase];\n    let gquat = groups[gbase + 1u];\n    let gcolor = groups[gbase + 2u];\n    let gscale = groups[gbase + 3u];\n    let gclip = groups[gbase + 4u];\n    let gbg = groups[gbase + 5u];\n    return vs_glyph_core(vi, inst, item, gpos, gquat, gcolor, gscale, gclip, gbg, group_valid);\n}",
            to: "struct DerivedSlotIn {\n    @location(0) x: f32,\n    @location(1) row: u32,\n    @location(2) glyph_and_wrap: u32,\n    @location(3) color: u32,\n    @location(4) item_and_group: u32,\n};\n\n@vertex\nfn vs_main(\n    @builtin(vertex_index) vi: u32,\n    in_slot: DerivedSlotIn,\n) -> VsOut {\n    let inst = DerivedSlot(\n        in_slot.x,\n        in_slot.row,\n        in_slot.glyph_and_wrap,\n        in_slot.color,\n        in_slot.item_and_group,\n    );\n    let group_valid = draw.draw_meta.y < params.max_groups;\n    return vs_glyph_core(\n        vi,\n        inst,\n        draw.item,\n        draw.group_cols[0],\n        draw.group_cols[1],\n        draw.group_cols[2],\n        draw.group_cols[3],\n        draw.group_cols[4],\n        draw.group_cols[5],\n        group_valid,\n    );\n}",
        },
        Edit {
            what: "desktop clip_boxes SSBO lookup replaced by draw.clip_box uniform",
            from: "    var clip_discard = false;\n    let clip_id = in.emoji_layer_clip.y;\n    if clip_id > 0u {\n        let u = (clip_boxes[clip_id - 1u] * vec4<f32>(in.world, 1.0)).xyz;\n        clip_discard = any(abs(u) > vec3<f32>(1.0));\n    }",
            to: "    var clip_discard = false;\n    if draw.draw_meta.x != 0u {\n        let u = (draw.clip_box * vec4<f32>(in.world, 1.0)).xyz;\n        clip_discard = any(abs(u) > vec3<f32>(1.0));\n    }",
        },
    ];
    let mut out = src.to_string();
    for e in &edits {
        let n = out.matches(e.from).count();
        assert_eq!(
            n, 1,
            "gles shader transform: anchor for {} matched {n} times, not once:\n{}",
            e.what, e.from
        );
        out = out.replacen(e.from, e.to, 1);
    }
    out
}
