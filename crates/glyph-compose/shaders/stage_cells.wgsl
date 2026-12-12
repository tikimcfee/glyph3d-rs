// stage_cells.wgsl — 3D Slug text and terminal cells for glyph-compose.
//
// One instance is either a solid fill (terminal panel, per-cell background, cursor, style
// lines) or one Slug glyph sampled from glyph-font's `FontAtlas` textures:
//   - `glyphmap` (RGBA32Uint, 1024 wide): texel `slot` = [curve_start, curve_count, mode, arg]
//   - `curves`   (RGBA32Uint, 1024 wide): curve c = texels 2c, 2c+1 =
//                 [P0.x, P0.y, P1.x, P1.y], [P2.x, P2.y, 0, 0] as u16-in-u32, normalised to
//                 the glyph's cell: x over one advance, y from descender (0) to ascender (1),
//                 Y UP (`assets/atlas/FORMAT.md`).
// Coverage is the analytic two-axis Slug evaluation the wall uses (`wall_cells.wgsl`,
// un-banded path), non-zero winding via abs(coverage).
//
// Instance rects are in "grid units" scaled by `draw.aux.xy` and offset by `draw.rect.xy`
// (terminals: one unit = one cell; UI text: one unit = one logical px), so a terminal's
// cached instance buffer depends only on its screen contents, never on its placement.
//
// Contracts: sRGB inputs decoded with the exact IEC 61966-2-1 EOTF on sRGB targets,
// premultiplied output, reverse-Z depth, oriented 3D clip box (see stage_shapes.wgsl).

const TEX_W: u32 = 1024u;
const MAX_CURVES: u32 = 512u;
const FLAG_CLIP: u32 = 1u;
const FLAG_TARGET_SRGB: u32 = 2u;
// Debug overdraw (`FLAG_DEBUG_OVERDRAW`): every fragment that would be written returns a constant
// heat increment instead, drawn by the compositor's additive (One/One, no depth) debug pipelines
// so overlapping draws accumulate toward warm orange/white.
const FLAG_DEBUG_OVERDRAW: u32 = 64u;
const OVERDRAW_HEAT: vec4<f32> = vec4<f32>(0.10, 0.035, 0.012, 0.10);

const KIND_FILL: u32 = 0u;
const KIND_GLYPH: u32 = 1u;

const MODE_BITMAP: u32 = 1u;
const MODE_SPRITE: u32 = 3u;

struct Draw {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    clip_box: mat4x4<f32>,
    // xy: grid origin in surface-local px; zw: unused.
    rect: vec4<f32>,
    // xy: local px per grid unit (cell size, or 1 for UI text); zw: unused.
    aux: vec4<f32>,
    color: vec4<f32>,
    // x: opacity, y: local z base, z: flag bits (as f32), w: unused.
    params: vec4<f32>,
};

@group(0) @binding(0) var<uniform> draw: Draw;
@group(1) @binding(0) var glyphmap: texture_2d<u32>;
@group(1) @binding(1) var curves: texture_2d<u32>;

struct CellIn {
    // [x, y, w, h] in grid units (top-left origin, +Y down).
    @location(0) rect: vec4<f32>,
    // Atlas slot (glyphs) or 0 (fills).
    @location(1) slot: u32,
    // sRGB RGBA8 colour, red in the low byte.
    @location(2) color: u32,
    @location(3) kind: u32,
    // Local z bias (larger = nearer).
    @location(4) z: f32,
};

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    // Glyph-cell coordinates: x over the advance, y UP from the descender.
    @location(0) glyph_uv: vec2<f32>,
    @location(1) world: vec3<f32>,
    @location(2) @interpolate(flat) color: vec4<f32>,
    // curve_start, curve_count, mode, arg (glyphs) / zeros (fills).
    @location(3) @interpolate(flat) glyph_meta: vec4<u32>,
    @location(4) @interpolate(flat) kind: u32,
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
        return vec3<f32>(srgb_channel_to_linear(c.x), srgb_channel_to_linear(c.y), srgb_channel_to_linear(c.z));
    }
    return c;
}

fn rot90(v: vec2<f32>) -> vec2<f32> {
    return vec2<f32>(v.y, -v.x);
}

// Analytic quadratic Bezier coverage along the +X ray over pixel window [lo, lo + 1/inv_w]
// (identical to wall_cells.wgsl's compute_coverage).
fn compute_coverage(lo: f32, inv_w: f32, p0: vec2<f32>, p1: vec2<f32>, p2: vec2<f32>) -> f32 {
    let all_above = p0.y > 0.0 && p1.y > 0.0 && p2.y > 0.0;
    let all_below = p0.y < 0.0 && p1.y < 0.0 && p2.y < 0.0;
    let all_left = p0.x <= lo && p1.x <= lo && p2.x <= lo;
    if all_above || all_below || all_left {
        return 0.0;
    }

    let a = p0 - 2.0 * p1 + p2;
    let b = p0 - p1;
    let c = p0;

    var t0 = -1.0;
    var t1 = -1.0;
    var solvable = true;

    if abs(a.y) >= 1e-5 {
        let radicand = b.y * b.y - a.y * c.y;
        if radicand > 0.0 {
            let s = sqrt(radicand);
            let q = b.y + select(-s, s, b.y >= 0.0);
            if b.y >= 0.0 {
                t0 = c.y / q;
                t1 = q / a.y;
            } else {
                t0 = q / a.y;
                t1 = c.y / q;
            }
        } else {
            solvable = false;
        }
    } else {
        let denom = p0.y - p2.y;
        if abs(denom) >= 1e-6 {
            let t = p0.y / denom;
            if p0.y < p2.y {
                t0 = -1.0;
                t1 = t;
            } else {
                t0 = t;
                t1 = -1.0;
            }
        } else {
            solvable = false;
        }
    }

    var result = 0.0;
    if solvable {
        if t0 >= 0.0 && t0 < 1.0 {
            let x = (a.x * t0 - 2.0 * b.x) * t0 + c.x;
            result += clamp((x - lo) * inv_w, 0.0, 1.0);
        }
        if t1 >= 0.0 && t1 < 1.0 {
            let x = (a.x * t1 - 2.0 * b.x) * t1 + c.x;
            result -= clamp((x - lo) * inv_w, 0.0, 1.0);
        }
    }
    return result;
}

@vertex
fn vs_cell(@builtin(vertex_index) vi: u32, inst: CellIn) -> VsOut {
    let corner = quad_corner(vi);
    var out: VsOut;
    out.kind = inst.kind;
    out.color = unpack_rgba8(inst.color);
    out.glyph_uv = vec2<f32>(corner.x, 1.0 - corner.y);
    out.glyph_meta = vec4<u32>(0u);

    var visible = inst.rect.z > 0.0 && inst.rect.w > 0.0 && out.color.a > 0.0;
    if inst.kind == KIND_GLYPH {
        let m = textureLoad(glyphmap, vec2<i32>(i32(inst.slot % TEX_W), i32(inst.slot / TEX_W)), 0);
        out.glyph_meta = m;
        // Blank slots, empty outlines and colour-emoji bitmaps (no emoji sheet here) draw nothing.
        visible = visible && inst.slot != 0u && m.y > 0u && m.z != MODE_BITMAP;
    }

    let grid = inst.rect.xy + corner * inst.rect.zw;
    let local = vec4<f32>(draw.rect.xy + grid * draw.aux.xy, draw.params.y + inst.z, 1.0);
    let world = draw.model * local;
    out.world = world.xyz / world.w;
    out.clip_pos = draw.view_proj * world;
    if !visible {
        // Degenerate triangle outside the clip volume.
        out.clip_pos = vec4<f32>(2.0, 2.0, 2.0, 1.0);
    }
    return out;
}

@fragment
fn fs_cell(in: VsOut) -> @location(0) vec4<f32> {
    // Pixel footprint in glyph-cell units, taken first in uniform control flow.
    let fw = max(fwidth(in.glyph_uv), vec2<f32>(1e-6));

    if (u32(draw.params.z) & FLAG_CLIP) != 0u {
        let u = (draw.clip_box * vec4<f32>(in.world, 1.0)).xyz;
        if any(abs(u) > vec3<f32>(1.0)) {
            discard;
        }
    }

    var cov = 1.0;
    if in.kind == KIND_GLYPH {
        let curve_start = in.glyph_meta.x;
        let curve_count = in.glyph_meta.y;
        let is_sprite = in.glyph_meta.z == MODE_SPRITE;

        var at = in.glyph_uv;
        var lo = at - 0.5 * fw;
        var hi = at + 0.5 * fw;
        if is_sprite {
            lo = max(lo, vec2<f32>(0.0));
            hi = min(hi, vec2<f32>(1.0));
            at = clamp(at, vec2<f32>(1e-4), vec2<f32>(1.0 - 1e-4));
        }
        let inv_w = vec2<f32>(1.0) / max(hi - lo, vec2<f32>(1e-6));
        lo = lo - at;

        var coverage = 0.0;
        let n = min(curve_count, MAX_CURVES);
        for (var i = 0u; i < n; i = i + 1u) {
            let ci = (curve_start + i) * 2u;
            let t0 = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
            let t1 = textureLoad(curves, vec2<i32>(i32((ci + 1u) % TEX_W), i32((ci + 1u) / TEX_W)), 0);
            let p0 = vec2<f32>(f32(t0.x), f32(t0.y)) / 65535.0 - at;
            let p1 = vec2<f32>(f32(t0.z), f32(t0.w)) / 65535.0 - at;
            let p2 = vec2<f32>(f32(t1.x), f32(t1.y)) / 65535.0 - at;
            coverage += compute_coverage(lo.x, inv_w.x, p0, p1, p2);
            coverage += compute_coverage(lo.y, inv_w.y, rot90(p0), rot90(p1), rot90(p2));
        }
        cov = clamp(abs(coverage) * 0.5, 0.0, 1.0);
        if is_sprite {
            cov *= f32(in.glyph_meta.w & 0xFFu) / 255.0;
        }
    }

    let a = in.color.a * cov * clamp(draw.params.x, 0.0, 1.0);
    if a <= 1.0 / 1024.0 {
        discard;
    }
    if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
        return OVERDRAW_HEAT;
    }
    return vec4<f32>(srgb_to_output(in.color.rgb) * a, a);
}
