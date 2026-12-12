// stage_shapes.wgsl — instanced 3D SDF rounded/bordered rectangles for glyph-compose.
//
// One instance = one `glyph_ui::UiRect` (or compositor chrome rect) in surface-local
// logical pixels (top-left origin, +Y down). The per-draw `model` matrix places that
// surface in world space (window slabs fold their +Y-down flip into `model`; HUD layers
// use a screen-space orthographic `view_proj`), so the same pipeline draws in-world 3D
// chrome and screen-space HUD.
//
// Contracts:
//   - Colours are sRGB in [0, 1]. With `FLAG_TARGET_SRGB` they are decoded with the exact
//     IEC 61966-2-1 EOTF (not pow 2.2) so the sRGB target re-encodes them losslessly.
//   - Output is premultiplied alpha (blend One / OneMinusSrcAlpha).
//   - Depth is reverse-Z (clear 0.0, compare GreaterEqual): larger local z = nearer.
//   - Oriented 3D clip: with `FLAG_CLIP`, fragments whose world position maps outside the
//     unit cube under `clip_box` are discarded.
//   - Grid mode (`style.w == 1`): the rect is a floor plane drawn as procedural grid lines
//     (`style.x` line width, `style.y` spacing), anti-aliased from the pixel footprint and
//     faded out where lines would go sub-pixel, so a distant floor never aliases into noise.

const FLAG_CLIP: u32 = 1u;
const FLAG_TARGET_SRGB: u32 = 2u;
// Debug overdraw (`FLAG_DEBUG_OVERDRAW`): every fragment that would be written returns a constant
// heat increment instead, drawn by the compositor's additive (One/One, no depth) debug pipelines
// so overlapping draws accumulate toward warm orange/white.
const FLAG_DEBUG_OVERDRAW: u32 = 64u;
const OVERDRAW_HEAT: vec4<f32> = vec4<f32>(0.10, 0.035, 0.012, 0.10);

struct Draw {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    clip_box: mat4x4<f32>,
    // Draw-specific rect (unused here).
    rect: vec4<f32>,
    // Draw-specific auxiliary values (unused here).
    aux: vec4<f32>,
    // Draw-specific colour (unused here).
    color: vec4<f32>,
    // x: opacity, y: local z base, z: flag bits (as f32), w: unused.
    params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> draw: Draw;

struct ShapeIn {
    // [x, y, w, h] in surface-local px (top-left origin, +Y down).
    @location(0) rect: vec4<f32>,
    @location(1) fill: vec4<f32>,
    @location(2) border: vec4<f32>,
    // x: border width, y: corner radius, z: local z bias (larger = nearer), w: mode (0 rect, 1 grid).
    @location(3) style: vec4<f32>,
    // Corner mask: 0 = all four; bits 1 = BL, 2 = BR, 4 = TR, 8 = TL.
    @location(4) corners: u32,
};

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    // Position relative to the rect centre, in local px (+Y down).
    @location(0) p: vec2<f32>,
    @location(1) world: vec3<f32>,
    @location(2) @interpolate(flat) half_size: vec2<f32>,
    @location(3) @interpolate(flat) fill: vec4<f32>,
    @location(4) @interpolate(flat) border: vec4<f32>,
    // Per-corner radii: TL, TR, BR, BL.
    @location(5) @interpolate(flat) radii: vec4<f32>,
    @location(6) @interpolate(flat) border_width: f32,
    // x: grid line width, y: grid spacing, z: unused, w: mode.
    @location(7) @interpolate(flat) grid: vec4<f32>,
};

const MODE_GRID: f32 = 1.0;

// Fringe (local px) added around every rect so the analytic AA edge is not cut off.
const AA_MARGIN: f32 = 1.0;

fn quad_corner(vi: u32) -> vec2<f32> {
    // Two triangles: (0,0) (1,0) (0,1) / (0,1) (1,0) (1,1).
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

// sRGB colour -> premultiplied output colour for the bound target.
fn premul_out(c: vec4<f32>) -> vec4<f32> {
    var rgb = c.rgb;
    if (u32(draw.params.z) & FLAG_TARGET_SRGB) != 0u {
        rgb = vec3<f32>(
            srgb_channel_to_linear(rgb.x),
            srgb_channel_to_linear(rgb.y),
            srgb_channel_to_linear(rgb.z),
        );
    }
    return vec4<f32>(rgb * c.a, c.a);
}

fn corner_on(mask: u32, bit: u32) -> f32 {
    return select(0.0, 1.0, mask == 0u || (mask & bit) != 0u);
}

@vertex
fn vs_shape(@builtin(vertex_index) vi: u32, inst: ShapeIn) -> VsOut {
    let corner = quad_corner(vi);
    let half = 0.5 * max(inst.rect.zw, vec2<f32>(0.0));
    let center = inst.rect.xy + half;
    let p = (corner * 2.0 - 1.0) * (half + vec2<f32>(AA_MARGIN));
    let local = vec4<f32>(center + p, draw.params.y + inst.style.z, 1.0);
    let world = draw.model * local;

    let r = clamp(inst.style.y, 0.0, min(half.x, half.y));
    var out: VsOut;
    out.clip_pos = draw.view_proj * world;
    out.p = p;
    out.world = world.xyz / world.w;
    out.half_size = half;
    out.fill = inst.fill;
    out.border = inst.border;
    out.radii = r * vec4<f32>(
        corner_on(inst.corners, 8u),
        corner_on(inst.corners, 4u),
        corner_on(inst.corners, 2u),
        corner_on(inst.corners, 1u),
    );
    out.border_width = max(inst.style.x, 0.0);
    out.grid = vec4<f32>(max(inst.style.x, 0.0), max(inst.style.y, 1.0), 0.0, inst.style.w);
    if inst.style.w == MODE_GRID {
        // The plane itself carries no AA fringe.
        out.p = (corner * 2.0 - 1.0) * half;
        out.clip_pos = draw.view_proj * (draw.model * vec4<f32>(center + out.p, draw.params.y + inst.style.z, 1.0));
        out.radii = vec4<f32>(0.0);
    }
    return out;
}

// Signed distance to a rounded box of half-size `half` with radius `r` (negative inside).
fn sd_round_box(p: vec2<f32>, half: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

@fragment
fn fs_shape(in: VsOut) -> @location(0) vec4<f32> {
    // Derivatives first, in uniform control flow.
    let fw = fwidth(in.p);
    let aa = max(0.5 * (fw.x + fw.y), 1e-4);

    if (u32(draw.params.z) & FLAG_CLIP) != 0u {
        let u = (draw.clip_box * vec4<f32>(in.world, 1.0)).xyz;
        if any(abs(u) > vec3<f32>(1.0)) {
            discard;
        }
    }

    if in.grid.w == MODE_GRID {
        let lw = in.grid.x;
        let spacing = in.grid.y;
        // Distance (local units) to the nearest line along each axis.
        let g = abs(fract(in.p / spacing + 0.5) - 0.5) * spacing;
        let fwg = max(fw, vec2<f32>(1e-4));
        let on = clamp(0.5 * lw / fwg - g / fwg + 0.5, vec2<f32>(0.0), vec2<f32>(1.0)) * min(vec2<f32>(1.0), lw / fwg);
        let line = max(on.x, on.y);
        // Fade where a grid cell shrinks toward a few pixels, and toward the plane's edge.
        let fade = clamp(1.0 - max(fwg.x, fwg.y) / (0.2 * spacing), 0.0, 1.0);
        let edge = clamp(1.0 - length(in.p / in.half_size), 0.0, 1.0);
        let c = premul_out(in.fill) * line * fade * edge * clamp(draw.params.x, 0.0, 1.0);
        if c.a <= 1.0 / 1024.0 {
            discard;
        }
        if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        return c;
    }

    // +Y is down: p.y < 0 is the top edge.
    var r = in.radii.w;
    if in.p.x < 0.0 && in.p.y < 0.0 {
        r = in.radii.x;
    } else if in.p.x >= 0.0 && in.p.y < 0.0 {
        r = in.radii.y;
    } else if in.p.x >= 0.0 && in.p.y >= 0.0 {
        r = in.radii.z;
    }

    let d = sd_round_box(in.p, in.half_size, r);
    let outer = clamp(0.5 - d / aa, 0.0, 1.0);
    var border_mix = 0.0;
    if in.border_width > 0.0 && in.border.a > 0.0 {
        border_mix = clamp(0.5 + (d + in.border_width) / aa, 0.0, 1.0);
    }
    let fill = premul_out(in.fill);
    let border = premul_out(in.border);
    let c = mix(fill, border, border_mix) * outer * clamp(draw.params.x, 0.0, 1.0);
    if c.a <= 1.0 / 1024.0 {
        discard;
    }
    if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
        return OVERDRAW_HEAT;
    }
    return c;
}
