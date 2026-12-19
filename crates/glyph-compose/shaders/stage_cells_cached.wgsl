// stage_cells_cached.wgsl — Fast 1-sample cached-glyph and fill shader for glyph-compose.
//
// Shares the exact `Draw` uniform and 32-byte `CellIn` (`CellInstance`) layout as `stage_cells.wgsl`:
//   - `KIND_FILL (0)`: solid fill (terminal panel, cell background, cursor, underline/strike).
//   - `KIND_GLYPH (1)`: samples scalar coverage from `StageCompositor`'s Slug-baked `R8Unorm`
//     (or `Rgba8Unorm` fallback) coverage atlas via `.r`, where `inst.slot` packs `(ax | ay << 16)`
//     in atlas texels, `draw.aux.zw` carries `[1.0 / atlas_w, 1.0 / atlas_h]`, and `draw.params.w`
//     carries the target `scale_factor` (default `1.0`).
//
// Contracts: sRGB inputs decoded in the vertex stage with exact IEC 61966-2-1 EOTF on sRGB
// targets, premultiplied output, reverse-Z depth, oriented 3D clip box (see stage_shapes.wgsl).

const FLAG_CLIP: u32 = 1u;
const FLAG_TARGET_SRGB: u32 = 2u;
const FLAG_DEBUG_OVERDRAW: u32 = 64u;
const OVERDRAW_HEAT: vec4<f32> = vec4<f32>(0.10, 0.035, 0.012, 0.10);

const KIND_FILL: u32 = 0u;
const KIND_GLYPH: u32 = 1u;

struct Draw {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    clip_box: mat4x4<f32>,
    // xy: grid origin in surface-local px; zw: unused.
    rect: vec4<f32>,
    // xy: local px per grid unit (cell size, or 1 for UI text); zw: 1.0 / atlas_px_size.
    aux: vec4<f32>,
    color: vec4<f32>,
    // x: opacity, y: local z base, z: flag bits (as f32), w: target scale_factor (>0; else 1.0).
    params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> draw: Draw;
@group(1) @binding(0) var glyph_atlas: texture_2d<f32>;
@group(1) @binding(1) var glyph_samp: sampler;

struct CellIn {
    // [x, y, w, h] in grid units (top-left origin, +Y down).
    @location(0) rect: vec4<f32>,
    // Packed `(ax | ay << 16)` atlas texel origin (glyphs) or 0 (fills).
    @location(1) slot: u32,
    // sRGB RGBA8 colour, red in the low byte.
    @location(2) color: u32,
    @location(3) kind: u32,
    // Local z bias (larger = nearer).
    @location(4) z: f32,
};

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) atlas_uv: vec2<f32>,
    @location(1) world: vec3<f32>,
    @location(2) @interpolate(flat) color: vec4<f32>,
    @location(3) @interpolate(flat) kind: u32,
    @location(4) @interpolate(flat) luma: f32,
};

fn quad_corner(vi: u32) -> vec2<f32> {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    return corners[vi % 6u];
}

fn unpack_rgba8(packed: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(packed & 0xFFu),
        f32((packed >> 8u) & 0xFFu),
        f32((packed >> 16u) & 0xFFu),
        f32((packed >> 24u) & 0xFFu),
    ) / 255.0;
}

fn srgb_channel_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn srgb_to_output(c: vec3<f32>) -> vec3<f32> {
    if (u32(draw.params.z) & FLAG_TARGET_SRGB) != 0u {
        return vec3<f32>(
            srgb_channel_to_linear(c.x),
            srgb_channel_to_linear(c.y),
            srgb_channel_to_linear(c.z),
        );
    }
    return c;
}

fn apply_text_gamma(cov: f32, luma: f32, gamma: f32) -> f32 {
    if cov <= 0.0 || cov >= 1.0 || abs(gamma - 1.0) <= 1e-4 {
        return cov;
    }
    let polarity = clamp(2.0 * luma - 0.65, -1.0, 1.0);
    let eff_gamma = pow(gamma, polarity);
    return pow(cov, eff_gamma);
}

@vertex
fn vs_cell_cached(@builtin(vertex_index) vi: u32, inst: CellIn) -> VsOut {
    var out: VsOut;
    out.kind = inst.kind;
    out.atlas_uv = vec2<f32>(0.0);
    out.world = vec3<f32>(0.0);
    out.color = vec4<f32>(0.0);
    out.luma = 0.0;
    if inst.rect.z <= 0.0 || inst.rect.w <= 0.0 || (inst.color >> 24u) == 0u {
        out.clip_pos = vec4<f32>(2.0, 2.0, 2.0, 1.0);
        return out;
    }

    let corner = quad_corner(vi);
    let rgba = unpack_rgba8(inst.color);
    out.luma = dot(rgba.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    out.color = vec4<f32>(srgb_to_output(rgba.rgb), rgba.a);

    if inst.kind == KIND_GLYPH {
        let ax = f32(inst.slot & 0xFFFFu);
        let ay = f32(inst.slot >> 16u);
        let scale = select(1.0, draw.params.w, draw.params.w > 0.0);
        let px_size = max(round(abs(inst.rect.zw * draw.aux.xy) * scale), vec2<f32>(1.0));
        out.atlas_uv = (vec2<f32>(ax, ay) + corner * px_size) * draw.aux.zw;
    }

    let grid = inst.rect.xy + corner * inst.rect.zw;
    let local = vec4<f32>(draw.rect.xy + grid * draw.aux.xy, draw.params.y + inst.z, 1.0);
    let world = draw.model * local;
    out.world = world.xyz / world.w;
    out.clip_pos = draw.view_proj * world;
    return out;
}

@fragment
fn fs_cell_cached(in: VsOut) -> @location(0) vec4<f32> {
    let flags = u32(draw.params.z);
    if (flags & FLAG_CLIP) != 0u {
        let u = (draw.clip_box * vec4<f32>(in.world, 1.0)).xyz;
        if any(abs(u) > vec3<f32>(1.0)) {
            discard;
        }
    }

    var cov = 1.0;
    if in.kind == KIND_GLYPH {
        let encoded = textureSampleLevel(glyph_atlas, glyph_samp, in.atlas_uv, 0.0).r;
        cov = encoded * encoded;
        if (flags & FLAG_TARGET_SRGB) != 0u {
            let text_gamma = select(1.0, draw.color.x, draw.color.x > 0.0);
            cov = apply_text_gamma(cov, in.luma, text_gamma);
        }
    }

    let a = in.color.a * cov * clamp(draw.params.x, 0.0, 1.0);
    if a <= 1.0 / 1024.0 {
        discard;
    }
    if (flags & FLAG_DEBUG_OVERDRAW) != 0u {
        return OVERDRAW_HEAT;
    }
    return vec4<f32>(in.color.rgb * a, a);
}
