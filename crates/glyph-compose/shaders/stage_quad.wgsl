// stage_quad.wgsl — 3D textured window slab for glyph-compose.
//
// Draws one quad covering `draw.rect` (surface-local px, top-left origin, +Y down) on the
// slab placed by `draw.model`, sampling a registered backing texture (a live glyph-engine
// render target or an external surface).
//
// Live-resize anchoring (`expect_px`): the slab shows `expect_px` texels across its rect.
// The texture (`tex_px` texels) is sampled 1:1 from the top-left, so it covers the fraction
// `tex_px / expect_px` of the rect; a stale frame from before a resize is never stretched.
// The uncovered margin is filled with the flat panel colour `draw.color`.
//
// Source crop (`FLAG_SRC_RECT`: `wp_viewport.set_source`, a CSD crop, a HiDPI buffer): `aux`
// is instead the texel region [x, y, w, h] to show, stretched across the whole rect (the host
// sizes the rect to the area the crop covers, so there is no margin). Sampling is clamped half a
// texel inside the region so linear filtering never bleeds in texels from outside the crop, and
// texel coordinates are normalized by the bound texture's own size.
//
// Contracts: sRGB inputs decoded with the exact EOTF on sRGB targets, premultiplied output,
// reverse-Z depth, oriented 3D clip box (see stage_shapes.wgsl).

const FLAG_CLIP: u32 = 1u;
const FLAG_TARGET_SRGB: u32 = 2u;
// The texture holds sRGB-encoded values in a non-sRGB format (decode after sampling).
const FLAG_TEXTURE_SRGB_VALUES: u32 = 4u;
// Sampled texture RGB is already premultiplied by its alpha.
const FLAG_PREMULTIPLIED: u32 = 8u;
// Force sampled alpha to 1.0 (e.g. XRGB8888 surfaces whose unused alpha byte may be 0).
const FLAG_FORCE_OPAQUE: u32 = 16u;
// `aux` is a texel source crop stretched across the rect.
const FLAG_SRC_RECT: u32 = 32u;
// Debug overdraw (`FLAG_DEBUG_OVERDRAW`): every fragment that would be written returns a constant
// heat increment instead, drawn by the compositor's additive (One/One, no depth) debug pipelines
// so overlapping draws accumulate toward warm orange/white.
const FLAG_DEBUG_OVERDRAW: u32 = 64u;
const OVERDRAW_HEAT: vec4<f32> = vec4<f32>(0.10, 0.035, 0.012, 0.10);

struct Draw {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    clip_box: mat4x4<f32>,
    // Quad rect [x, y, w, h] in surface-local px.
    rect: vec4<f32>,
    // xy: tex_px (backing texture size), zw: expect_px (texels the rect is meant to show);
    // with FLAG_SRC_RECT the source crop [x, y, w, h] in texels.
    aux: vec4<f32>,
    // Margin panel colour (sRGB) for the area the texture does not cover.
    color: vec4<f32>,
    // x: opacity, y: local z, z: flag bits (as f32), w: unused.
    params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> draw: Draw;
@group(1) @binding(0) var slab_tex: texture_2d<f32>;
@group(1) @binding(1) var slab_samp: sampler;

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

fn linear_channel_to_srgb(l: f32) -> f32 {
    let x = max(l, 0.0);
    if x <= 0.0031308 {
        return x * 12.92;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn srgb_to_linear3(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(srgb_channel_to_linear(c.x), srgb_channel_to_linear(c.y), srgb_channel_to_linear(c.z));
}

fn linear_to_srgb3(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(linear_channel_to_srgb(c.x), linear_channel_to_srgb(c.y), linear_channel_to_srgb(c.z));
}

@vertex
fn vs_quad(@builtin(vertex_index) vi: u32) -> VsOut {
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
fn fs_quad(in: VsOut) -> @location(0) vec4<f32> {
    let flags = u32(draw.params.z);
    if (flags & FLAG_CLIP) != 0u {
        let u = (draw.clip_box * vec4<f32>(in.world, 1.0)).xyz;
        if any(abs(u) > vec3<f32>(1.0)) {
            discard;
        }
    }

    var tex_px = max(draw.aux.xy, vec2<f32>(1.0));
    let expect_px = select(tex_px, draw.aux.zw, draw.aux.z > 0.0 && draw.aux.w > 0.0);
    // Texel this fragment shows when the slab maps 1:1 onto expect_px texels.
    var texel = in.uv * expect_px;
    var covered = texel.x < tex_px.x && texel.y < tex_px.y;
    if (flags & FLAG_SRC_RECT) != 0u {
        let origin = draw.aux.xy;
        let size = max(draw.aux.zw, vec2<f32>(1.0 / 256.0));
        let inset = min(vec2<f32>(0.5), 0.5 * size);
        texel = clamp(origin + in.uv * size, origin + inset, origin + size - inset);
        tex_px = max(vec2<f32>(textureDimensions(slab_tex)), vec2<f32>(1.0));
        covered = true;
    }

    let opacity = clamp(draw.params.x, 0.0, 1.0);
    var lin: vec3<f32>;
    var alpha: f32;
    var is_premul = false;
    if covered {
        let s = textureSampleLevel(slab_tex, slab_samp, texel / tex_px, 0.0);
        alpha = select(s.a, 1.0, (flags & FLAG_FORCE_OPAQUE) != 0u);
        is_premul = (flags & FLAG_PREMULTIPLIED) != 0u && (flags & FLAG_FORCE_OPAQUE) == 0u;
        if (flags & FLAG_TEXTURE_SRGB_VALUES) != 0u {
            if (flags & FLAG_TARGET_SRGB) == 0u {
                // Target is already non-sRGB (sRGB-encoded); skip redundant EOTF->OETF pow() round-trip!
                lin = s.rgb;
            } else if is_premul && alpha > 1.0 / 1024.0 {
                lin = srgb_to_linear3(clamp(s.rgb / alpha, vec3<f32>(0.0), vec3<f32>(1.0))) * alpha;
            } else {
                lin = srgb_to_linear3(s.rgb);
            }
        } else {
            lin = s.rgb;
        }
    } else {
        lin = srgb_to_linear3(draw.color.rgb);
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
        if covered && (flags & FLAG_TEXTURE_SRGB_VALUES) != 0u {
            if is_premul {
                return vec4<f32>(lin * opacity, a);
            }
            return vec4<f32>(lin * a, a);
        }
        let straight = select(lin, clamp(lin / max(alpha, 1.0 / 1024.0), vec3<f32>(0.0), vec3<f32>(1.0)), is_premul);
        let srgb = linear_to_srgb3(straight);
        return vec4<f32>(srgb * a, a);
    }
    if is_premul {
        return vec4<f32>(lin * opacity, a);
    }
    return vec4<f32>(lin * a, a);
}
