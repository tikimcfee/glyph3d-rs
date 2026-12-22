// stage_quad_nv12.wgsl — 2-plane NV12 (`R8Unorm` Y + `Rg8Unorm` UV) textured window slab.
//
// Samples two standard hardware-universally-supported textures (`R8Unorm` full-res luma +
// `Rg8Unorm` half-res interleaved chroma) so both macOS Metal (where `wgpu-hal` lacks
// `TextureFormat::NV12`) and Linux Vulkan render zero-copy NV12 frames cleanly through one shader.
//
// Color math: ITU-R BT.709 Y'CbCr (limited/video range [16..235]/[16..240] by default, or full
// range [0..255] when FLAG_NV12_FULL_RANGE is set) -> sRGB R'G'B' -> linear RGB on sRGB targets,
// premultiplied output, reverse-Z depth, oriented 3D clip box (exact same `struct Draw` ABI as
// `stage_quad.wgsl`).

const FLAG_CLIP: u32 = 1u;
const FLAG_TARGET_SRGB: u32 = 2u;
// When set, Y and Cb/Cr occupy full [0..1] range (centered at 128/255); when clear, BT.709
// limited/video range (Y in [16..235]/255, Cb/Cr in [16..240]/255).
const FLAG_NV12_FULL_RANGE: u32 = 4u;
// `aux` is a texel source crop stretched across the rect.
const FLAG_SRC_RECT: u32 = 32u;
// Debug overdraw (`FLAG_DEBUG_OVERDRAW`).
const FLAG_DEBUG_OVERDRAW: u32 = 64u;
const OVERDRAW_HEAT: vec4<f32> = vec4<f32>(0.10, 0.035, 0.012, 0.10);

struct Draw {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    clip_box: mat4x4<f32>,
    // Quad rect [x, y, w, h] in surface-local px.
    rect: vec4<f32>,
    // xy: tex_px (backing Y plane size), zw: expect_px (texels the rect is meant to show);
    // with FLAG_SRC_RECT the source crop [x, y, w, h] in Y texels.
    aux: vec4<f32>,
    // Margin panel colour (sRGB) for the area the texture does not cover.
    color: vec4<f32>,
    // x: opacity, y: local z, z: flag bits (as f32), w: unused.
    params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> draw: Draw;
@group(1) @binding(0) var y_tex: texture_2d<f32>;
@group(1) @binding(1) var uv_tex: texture_2d<f32>;
@group(1) @binding(2) var plane_samp: sampler;

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    // Position inside the rect in [0, 1]^2 (top-left origin).
    @location(0) uv: vec2<f32>,
    @location(1) world: vec3<f32>,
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

fn srgb_channel_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear3(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_channel_to_linear(c.x),
        srgb_channel_to_linear(c.y),
        srgb_channel_to_linear(c.z),
    );
}

fn bt709_to_srgb(y_raw: f32, uv_raw: vec2<f32>, full_range: bool) -> vec3<f32> {
    var y: f32;
    var cb: f32;
    var cr: f32;
    if full_range {
        y = y_raw;
        cb = uv_raw.x - (128.0 / 255.0);
        cr = uv_raw.y - (128.0 / 255.0);
    } else {
        y = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
        cb = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
        cr = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
    }
    // ITU-R BT.709 matrix (Kr = 0.2126, Kg = 0.7152, Kb = 0.0722).
    let r = y + 1.5748 * cr;
    let g = y - 0.18732427 * cb - 0.46812427 * cr;
    let b = y + 1.8556 * cb;
    return clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0));
}

@vertex
fn vs_quad_nv12(@builtin(vertex_index) vi: u32) -> VsOut {
    let corner = quad_corner(vi);
    let local = vec4<f32>(draw.rect.xy + corner * draw.rect.zw, draw.params.y, 1.0);
    let world = draw.model * local;
    var out: VsOut;
    out.clip_pos = draw.view_proj * world;
    out.uv = corner;
    out.world = world.xyz / world.w;
    return out;
}

@fragment
fn fs_quad_nv12(in: VsOut) -> @location(0) vec4<f32> {
    let flags = u32(draw.params.z);
    if (flags & FLAG_CLIP) != 0u {
        let u = (draw.clip_box * vec4<f32>(in.world, 1.0)).xyz;
        if any(abs(u) > vec3<f32>(1.0)) {
            discard;
        }
    }

    let tex_px = max(draw.aux.xy, vec2<f32>(1.0));
    let expect_px = select(tex_px, draw.aux.zw, draw.aux.z > 0.0 && draw.aux.w > 0.0);
    let texel = in.uv * expect_px;
    var covered = texel.x < tex_px.x && texel.y < tex_px.y;
    var y_coord = texel / tex_px;
    var uv_coord = y_coord;
    if (flags & FLAG_SRC_RECT) != 0u {
        let origin = draw.aux.xy;
        let size = max(draw.aux.zw, vec2<f32>(1.0 / 256.0));
        let y_dims = max(vec2<f32>(textureDimensions(y_tex)), vec2<f32>(1.0));
        let uv_dims = max(vec2<f32>(textureDimensions(uv_tex)), vec2<f32>(1.0));
        let y_inset = min(vec2<f32>(0.5), 0.5 * size);
        let y_texel = clamp(origin + in.uv * size, origin + y_inset, origin + size - y_inset);
        y_coord = y_texel / y_dims;
        let crop_origin = origin / y_dims;
        let crop_size = size / y_dims;
        let uv_inset = min(vec2<f32>(0.5) / uv_dims, 0.5 * crop_size);
        uv_coord = clamp(
            crop_origin + in.uv * crop_size,
            crop_origin + uv_inset,
            crop_origin + crop_size - uv_inset,
        );
        covered = true;
    }

    let opacity = clamp(draw.params.x, 0.0, 1.0);
    var rgb_srgb: vec3<f32>;
    var alpha: f32;
    if covered {
        let y_sample = textureSampleLevel(y_tex, plane_samp, y_coord, 0.0).r;
        let uv_sample = textureSampleLevel(uv_tex, plane_samp, uv_coord, 0.0).rg;
        let full_range = (flags & FLAG_NV12_FULL_RANGE) != 0u;
        rgb_srgb = bt709_to_srgb(y_sample, uv_sample, full_range);
        alpha = 1.0;
    } else {
        rgb_srgb = draw.color.rgb;
        alpha = draw.color.a;
    }

    let a = alpha * opacity;
    if a <= 1.0 / 1024.0 {
        discard;
    }
    if (flags & FLAG_DEBUG_OVERDRAW) != 0u {
        return OVERDRAW_HEAT;
    }
    if (flags & FLAG_TARGET_SRGB) == 0u {
        return vec4<f32>(rgb_srgb * a, a);
    }
    let lin = srgb_to_linear3(rgb_srgb);
    return vec4<f32>(lin * a, a);
}
