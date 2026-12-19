// stage_cells.wgsl — 3D Slug text, colour emoji, and terminal cells for glyph-compose.
//
// One instance is either a solid fill (terminal panel, per-cell background, cursor, style
// lines), one Slug glyph/sprite sampled from `StageCompositor`'s 4x4 banded Slug textures
// (re-encoded from glyph-font's `FontAtlas` on upload), or one colour-emoji bitmap cell
// sampled from `StageCompositor`'s sparse `Rgba8UnormSrgb` `D2Array` (`emoji_tex`):
//   - `glyphmap` (RGBA32Uint, 1024 wide): texel `slot` = [band_start, curve_count, mode, extra],
//                 where `extra` is the packed u8 tight glyph bbox `[bx0, by0, bx1, by1]` for
//                 outline glyphs (`mode == 0`), the sparse emoji cell index for colour emoji
//                 (`mode == MODE_BITMAP`), or `arg` for sprites (`mode == MODE_SPRITE`).
//   - `curves`   (RGBA32Uint, 1024 wide): at `band_start`:
//                 - texel +0 = 4 H-band headers, texel +1 = 4 V-band headers
//                   (each u32 = `(offset_from_data_base & 0xFFFF) | (count << 16)`),
//                 - texel +(2 + i) = 1 curve entry packed into 16 B:
//                   `[p0x | p0y<<16, p1x | p1y<<16, p2x | p2y<<16, max_x | max_y<<16]`
//                   as u16-in-u32 normalised to the glyph's cell (x over one advance, y from
//                   descender 0 to ascender 1, Y UP, `assets/atlas/FORMAT.md`), sorted by
//                   descending `max_x` (H-bands) or `max_y` (V-bands) for early-out.
//   - `emoji_tex` (`Rgba8UnormSrgb` D2Array) + `emoji_samp` + `atlas_params` (`EmojiAtlasParams`):
//                 premultiplied-space box-filtered straight-alpha colour-emoji mips.
// Coverage is evaluated with 2x2 subpixel-stratified, Lengyel axis-weighted Slug evaluation
// (eliminating the 0.25 -> 0.75 discontinuity on axis-aligned stems while sharing curve loads
// whenever both sub-rays fall in the same band), followed by luminance-aware perceptual gamma
// correction (`linear-corrected`) on sRGB targets.
//
// `draw.color` (unused by fills/cells before) carries optional live text-rendering parameters:
//   - `draw.color.x`: perceptual `text_gamma` (> 0; `<= 0` falls back to neutral `1.0`).
//   - `draw.color.y`: reconstruction filter `text_softness` (> 0; `<= 0` falls back to `1.0`).
//
// Instance rects are in "grid units" scaled by `draw.aux.xy` and offset by `draw.rect.xy`
// (terminals: one unit = one cell; UI text: one unit = one logical px), so a terminal's
// cached instance buffer depends only on its screen contents, never on its placement.
//
// Contracts: sRGB inputs decoded with the exact IEC 61966-2-1 EOTF on sRGB targets,
// premultiplied output, reverse-Z depth, oriented 3D clip box (see stage_shapes.wgsl).

const TEX_W: u32 = 1024u;
const MAX_CURVES: u32 = 512u;
const NO_CELL: u32 = 0xFFFFFFFFu;
const FLAG_CLIP: u32 = 1u;
const FLAG_TARGET_SRGB: u32 = 2u;
// Debug overdraw (`FLAG_DEBUG_OVERDRAW`): every fragment that would be written returns a constant
// heat increment instead, drawn by the compositor's additive (One/One, no depth) debug pipelines
// so overlapping draws accumulate toward warm orange/white.
const FLAG_DEBUG_OVERDRAW: u32 = 64u;
const FLAG_BAKE_SQRT: u32 = 128u;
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

struct EmojiAtlasParams {
    cell_size: vec2<u32>,
    cols: u32,
    rows: u32,
    layer_size: vec2<f32>,
    layers: u32,
    mip_levels: u32,
};

@group(0) @binding(0) var<uniform> draw: Draw;
@group(1) @binding(0) var glyphmap: texture_2d<u32>;
@group(1) @binding(1) var curves: texture_2d<u32>;
@group(1) @binding(2) var emoji_tex: texture_2d_array<f32>;
@group(1) @binding(3) var emoji_samp: sampler;
@group(1) @binding(4) var<uniform> atlas_params: EmojiAtlasParams;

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
    // band_start, curve_count, mode, packed u8 bbox (outlines) or arg (sprites) / zeros (fills).
    @location(3) @interpolate(flat) glyph_meta: vec4<u32>,
    @location(4) @interpolate(flat) kind: u32,
    // Perceptual sRGB foreground luminance in [0, 1] for `linear-corrected` text gamma.
    @location(5) @interpolate(flat) luma: f32,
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

fn linear_channel_to_srgb(l: f32) -> f32 {
    let x = max(l, 0.0);
    if x <= 0.0031308 {
        return x * 12.92;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn linear_to_srgb3(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_channel_to_srgb(c.x),
        linear_channel_to_srgb(c.y),
        linear_channel_to_srgb(c.z),
    );
}

fn srgb_to_output(c: vec3<f32>) -> vec3<f32> {
    if (u32(draw.params.z) & FLAG_TARGET_SRGB) != 0u {
        return vec3<f32>(srgb_channel_to_linear(c.x), srgb_channel_to_linear(c.y), srgb_channel_to_linear(c.z));
    }
    return c;
}

// Analytic quadratic Bezier coverage along the +X ray for two adjacent sub-boxes
// `[-sub_w, 0]` (left/bottom) and `[0, +sub_w]` (right/top) around `mid`.
// Returns `vec4(cov_a, cov_b, wgt_a, wgt_b)` where weights peak at each sub-box center
// and drop to zero outside it (Eric Lengyel's axis-weighted Slug formulation).
fn compute_coverage_pair(
    sub_w: f32,
    inv_sub_w: f32,
    p0: vec2<f32>,
    p1: vec2<f32>,
    p2: vec2<f32>,
) -> vec4<f32> {
    let all_above = p0.y > 0.0 && p1.y > 0.0 && p2.y > 0.0;
    let all_below = p0.y < 0.0 && p1.y < 0.0 && p2.y < 0.0;
    let all_left = p0.x <= -sub_w && p1.x <= -sub_w && p2.x <= -sub_w;
    if all_above || all_below || all_left {
        return vec4<f32>(0.0);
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

    var cov_a = 0.0;
    var cov_b = 0.0;
    var wgt_a = 0.0;
    var wgt_b = 0.0;
    if solvable {
        if t0 >= 0.0 && t0 < 1.0 {
            let x = (a.x * t0 - 2.0 * b.x) * t0 + c.x;
            let s = x * inv_sub_w;
            let ua = clamp(s + 1.0, 0.0, 1.0);
            let ub = clamp(s, 0.0, 1.0);
            cov_a += ua;
            cov_b += ub;
            wgt_a = max(wgt_a, 1.0 - abs(2.0 * ua - 1.0));
            wgt_b = max(wgt_b, 1.0 - abs(2.0 * ub - 1.0));
        }
        if t1 >= 0.0 && t1 < 1.0 {
            let x = (a.x * t1 - 2.0 * b.x) * t1 + c.x;
            let s = x * inv_sub_w;
            let ua = clamp(s + 1.0, 0.0, 1.0);
            let ub = clamp(s, 0.0, 1.0);
            cov_a -= ua;
            cov_b -= ub;
            wgt_a = max(wgt_a, 1.0 - abs(2.0 * ua - 1.0));
            wgt_b = max(wgt_b, 1.0 - abs(2.0 * ub - 1.0));
        }
    }
    return vec4<f32>(cov_a, cov_b, wgt_a, wgt_b);
}

fn combine_axis(xc: f32, yc: f32, xw: f32, yw: f32) -> f32 {
    let ax = clamp(abs(xc), 0.0, 1.0);
    let ay = clamp(abs(yc), 0.0, 1.0);
    let w = xw + yw;
    let weighted = select(0.0, (ax * xw + ay * yw) / w, w > 1e-5);
    return clamp(max(weighted, min(ax, ay)), 0.0, 1.0);
}

fn band_entry(hdr: vec4<u32>, band: u32) -> u32 {
    return select(
        select(hdr.x, hdr.y, band == 1u),
        select(hdr.z, hdr.w, band == 3u),
        band >= 2u,
    );
}

fn apply_text_gamma(cov: f32, luma: f32, gamma: f32) -> f32 {
    if cov <= 0.0 || cov >= 1.0 || abs(gamma - 1.0) <= 1e-4 {
        return cov;
    }
    // Ghostty-style luminance-aware perceptual gamma (`linear-corrected`):
    // bright foregrounds soften linear-blending glare (`gamma > 1`); dark foregrounds on
    // light backgrounds invert the exponent so dark strokes keep crisp optical weight.
    let polarity = clamp(2.0 * luma - 0.65, -1.0, 1.0);
    let eff_gamma = pow(gamma, polarity);
    return pow(cov, eff_gamma);
}

@vertex
fn vs_cell(@builtin(vertex_index) vi: u32, inst: CellIn) -> VsOut {
    let corner = quad_corner(vi);
    var out: VsOut;
    out.kind = inst.kind;
    let rgba = unpack_rgba8(inst.color);
    out.luma = dot(rgba.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    out.color = vec4<f32>(srgb_to_output(rgba.rgb), rgba.a);
    out.glyph_meta = vec4<u32>(0u);

    var u0 = 0.0;
    var u1 = 1.0;
    var v0 = 0.0;
    var v1 = 1.0;
    var visible = inst.rect.z > 0.0 && inst.rect.w > 0.0 && out.color.a > 0.0;
    if inst.kind == KIND_GLYPH {
        let m = textureLoad(glyphmap, vec2<i32>(i32(inst.slot % TEX_W), i32(inst.slot / TEX_W)), 0);
        out.glyph_meta = m;
        if m.z == MODE_BITMAP {
            // Colour-emoji bitmap slot: m.w holds the dense sparse emoji cell index.
            // Use full uncropped [0..1] UV (aspect-true centering is already baked into inst.rect).
            let capacity = atlas_params.cols * atlas_params.rows * atlas_params.layers;
            visible = visible
                && inst.slot != 0u
                && m.w != NO_CELL
                && atlas_params.cols > 0u
                && atlas_params.rows > 0u
                && atlas_params.layers > 0u
                && m.w < capacity;
        } else {
            // Blank slots and empty outlines draw nothing.
            visible = visible && inst.slot != 0u && m.y > 0u;
            // Tight glyph bounding-box quad cropping (outline glyphs: m.z == 0, packed u8 bbox in m.w).
            // Cuts empty ascender/descender/sidebearing fragment area by ~50-65% while keeping AA fringe.
            if visible && m.z == 0u {
                let bx0 = f32(m.w & 0xFFu) / 255.0;
                let by0 = f32((m.w >> 8u) & 0xFFu) / 255.0;
                let bx1 = f32((m.w >> 16u) & 0xFFu) / 255.0;
                let by1 = f32((m.w >> 24u) & 0xFFu) / 255.0;
                // Keep enough AA fringe for the active reconstruction filter width `text_softness`.
                let softness = select(1.0, draw.color.y, draw.color.y > 0.0);
                let cell_px = max(abs(inst.rect.zw * draw.aux.xy), vec2<f32>(1.0));
                let pad = max(vec2<f32>(0.06), vec2<f32>(0.5 * softness + 0.75) / cell_px);
                u0 = clamp(bx0 - pad.x, 0.0, 1.0);
                u1 = clamp(bx1 + pad.x, u0, 1.0);
                v0 = clamp(by0 - pad.y, 0.0, 1.0);
                v1 = clamp(by1 + pad.y, v0, 1.0);
            }
        }
    }

    let uv = vec2<f32>(mix(u0, u1, corner.x), mix(v0, v1, 1.0 - corner.y));
    out.glyph_uv = uv;
    let grid_corner = vec2<f32>(uv.x, 1.0 - uv.y);
    let grid = inst.rect.xy + grid_corner * inst.rect.zw;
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
    // Isotropic Euclidean pixel footprint in glyph-cell units, taken first in uniform control flow.
    let dux = dpdx(in.glyph_uv);
    let duy = dpdy(in.glyph_uv);
    let fw = max(
        vec2<f32>(length(vec2<f32>(dux.x, duy.x)), length(vec2<f32>(dux.y, duy.y))),
        vec2<f32>(1e-6),
    );

    let flags = u32(draw.params.z);
    if (flags & FLAG_CLIP) != 0u {
        let u = (draw.clip_box * vec4<f32>(in.world, 1.0)).xyz;
        if any(abs(u) > vec3<f32>(1.0)) {
            discard;
        }
    }

    if in.kind == KIND_GLYPH && in.glyph_meta.z == MODE_BITMAP {
        let cell_idx = in.glyph_meta.w;
        let per_layer = atlas_params.cols * atlas_params.rows;
        if atlas_params.cols == 0u || atlas_params.rows == 0u || cell_idx >= per_layer * atlas_params.layers {
            discard;
        }
        let emoji_layer = cell_idx / per_layer;
        let rem = cell_idx % per_layer;
        let cell_col = rem % atlas_params.cols;
        let cell_row = rem / atlas_params.cols;
        let cell_f = vec2<f32>(atlas_params.cell_size);
        let cell_xy = vec2<f32>(f32(cell_col), f32(cell_row)) * cell_f;
        let local_uv = vec2<f32>(in.glyph_uv.x, 1.0 - in.glyph_uv.y);
        // Screen-space derivatives in cell texels; scale half-texel inset to the sampled mip level
        // so bilinear/trilinear filtering never bleeds across neighbouring sparse emoji cells.
        let grad_x = vec2<f32>(dux.x, -dux.y);
        let grad_y = vec2<f32>(duy.x, -duy.y);
        let max_mip_shift = min(max(atlas_params.mip_levels, 1u) - 1u, 3u);
        let max_mip_scale = f32(1u << max_mip_shift);
        let mip_scale = clamp(max(length(grad_x * cell_f), length(grad_y * cell_f)), 1.0, max_mip_scale);
        let inset = vec2<f32>(0.5 * mip_scale);
        let span = max(cell_f - 2.0 * inset, vec2<f32>(1.0));
        let emoji_uv = (cell_xy + inset + local_uv * span) / atlas_params.layer_size;
        let uv_scale = span / atlas_params.layer_size;
        let s = textureSampleGrad(
            emoji_tex,
            emoji_samp,
            emoji_uv,
            i32(emoji_layer),
            grad_x * uv_scale,
            grad_y * uv_scale,
        );
        let a = s.a * in.color.a * clamp(draw.params.x, 0.0, 1.0);
        if a <= 1.0 / 1024.0 {
            discard;
        }
        if (flags & FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        // `emoji_tex` is `Rgba8UnormSrgb` (straight alpha, hardware sRGB EOTF decoded on sample):
        // keep linear RGB for sRGB targets; apply exact IEC OETF for non-sRGB targets.
        // Never tint emoji RGB by terminal foreground colour; premultiply by final alpha `a`.
        var rgb = s.rgb;
        if (flags & FLAG_TARGET_SRGB) == 0u {
            rgb = linear_to_srgb3(rgb);
        }
        return vec4<f32>(rgb * a, a);
    }

    var cov = 1.0;
    if in.kind == KIND_GLYPH {
        let curve_start = in.glyph_meta.x;
        let is_sprite = in.glyph_meta.z == MODE_SPRITE;
        let softness = select(1.0, draw.color.y, draw.color.y > 0.0);
        let eff_fw = select(fw * softness, fw, is_sprite);

        var lo_abs = in.glyph_uv - 0.5 * eff_fw;
        var hi = in.glyph_uv + 0.5 * eff_fw;
        if is_sprite {
            lo_abs = max(lo_abs, vec2<f32>(0.0));
            hi = min(hi, vec2<f32>(1.0));
        }
        let mid = 0.5 * (lo_abs + hi);
        let sub_w = max(0.5 * (hi - lo_abs), vec2<f32>(1e-6));
        let inv_sub_w = vec2<f32>(1.0) / sub_w;

        // 4x4 banded Slug (16 B / 1 texel per curve, descending max_x/max_y early-out).
        let bbox_packed = select(in.glyph_meta.w, 0xFFFF0000u, is_sprite);
        let bx0 = f32(bbox_packed & 0xFFu) / 255.0;
        let by0 = f32((bbox_packed >> 8u) & 0xFFu) / 255.0;
        let bx1 = f32((bbox_packed >> 16u) & 0xFFu) / 255.0;
        let by1 = f32((bbox_packed >> 24u) & 0xFFu) / 255.0;

        cov = 0.0;
        if hi.x >= bx0 && lo_abs.x <= bx1 && hi.y >= by0 && lo_abs.y <= by1 {
            let h_hdr = textureLoad(
                curves,
                vec2<i32>(i32(curve_start % TEX_W), i32(curve_start / TEX_W)),
                0,
            );
            let v_hdr = textureLoad(
                curves,
                vec2<i32>(i32((curve_start + 1u) % TEX_W), i32((curve_start + 1u) / TEX_W)),
                0,
            );
            let data_base = curve_start + 2u;

            var y0 = mid.y - 0.5 * sub_w.y;
            var y1 = mid.y + 0.5 * sub_w.y;
            var x0 = mid.x - 0.5 * sub_w.x;
            var x1 = mid.x + 0.5 * sub_w.x;
            if is_sprite {
                y0 = clamp(y0, 1e-4, 1.0 - 1e-4);
                y1 = clamp(y1, 1e-4, 1.0 - 1e-4);
                x0 = clamp(x0, 1e-4, 1.0 - 1e-4);
                x1 = clamp(x1, 1e-4, 1.0 - 1e-4);
            }

            // Four 2x2 sub-boxes: BL (bottom-left), BR, TL (top-left), TR.
            var xc_bl = 0.0;
            var xc_br = 0.0;
            var xw_bl = 0.0;
            var xw_br = 0.0;
            var xc_tl = 0.0;
            var xc_tr = 0.0;
            var xw_tl = 0.0;
            var xw_tr = 0.0;

            let bh = max(by1 - by0, 1.0 / 255.0);
            let hb0 = u32(clamp(floor((y0 - by0) / bh * 4.0), 0.0, 3.0));
            let hb1 = u32(clamp(floor((y1 - by0) / bh * 4.0), 0.0, 3.0));
            if hb0 == hb1 {
                let h_entry = band_entry(h_hdr, hb0);
                let h_start = data_base + (h_entry & 0xFFFFu);
                let h_cnt = min(h_entry >> 16u, MAX_CURVES);
                for (var i = 0u; i < h_cnt; i = i + 1u) {
                    let ci = h_start + i;
                    let t = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
                    let max_x = f32(t.w & 0xFFFFu) / 65535.0;
                    if max_x <= lo_abs.x {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r0 = compute_coverage_pair(
                        sub_w.x,
                        inv_sub_w.x,
                        vec2<f32>(q0.x - mid.x, q0.y - y0),
                        vec2<f32>(q1.x - mid.x, q1.y - y0),
                        vec2<f32>(q2.x - mid.x, q2.y - y0),
                    );
                    xc_bl += r0.x;
                    xc_br += r0.y;
                    xw_bl = max(xw_bl, r0.z);
                    xw_br = max(xw_br, r0.w);
                    let r1 = compute_coverage_pair(
                        sub_w.x,
                        inv_sub_w.x,
                        vec2<f32>(q0.x - mid.x, q0.y - y1),
                        vec2<f32>(q1.x - mid.x, q1.y - y1),
                        vec2<f32>(q2.x - mid.x, q2.y - y1),
                    );
                    xc_tl += r1.x;
                    xc_tr += r1.y;
                    xw_tl = max(xw_tl, r1.z);
                    xw_tr = max(xw_tr, r1.w);
                }
            } else {
                let h0_entry = band_entry(h_hdr, hb0);
                let h0_start = data_base + (h0_entry & 0xFFFFu);
                let h0_cnt = min(h0_entry >> 16u, MAX_CURVES);
                for (var i = 0u; i < h0_cnt; i = i + 1u) {
                    let ci = h0_start + i;
                    let t = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
                    let max_x = f32(t.w & 0xFFFFu) / 65535.0;
                    if max_x <= lo_abs.x {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r0 = compute_coverage_pair(
                        sub_w.x,
                        inv_sub_w.x,
                        vec2<f32>(q0.x - mid.x, q0.y - y0),
                        vec2<f32>(q1.x - mid.x, q1.y - y0),
                        vec2<f32>(q2.x - mid.x, q2.y - y0),
                    );
                    xc_bl += r0.x;
                    xc_br += r0.y;
                    xw_bl = max(xw_bl, r0.z);
                    xw_br = max(xw_br, r0.w);
                }
                let h1_entry = band_entry(h_hdr, hb1);
                let h1_start = data_base + (h1_entry & 0xFFFFu);
                let h1_cnt = min(h1_entry >> 16u, MAX_CURVES);
                for (var i = 0u; i < h1_cnt; i = i + 1u) {
                    let ci = h1_start + i;
                    let t = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
                    let max_x = f32(t.w & 0xFFFFu) / 65535.0;
                    if max_x <= lo_abs.x {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r1 = compute_coverage_pair(
                        sub_w.x,
                        inv_sub_w.x,
                        vec2<f32>(q0.x - mid.x, q0.y - y1),
                        vec2<f32>(q1.x - mid.x, q1.y - y1),
                        vec2<f32>(q2.x - mid.x, q2.y - y1),
                    );
                    xc_tl += r1.x;
                    xc_tr += r1.y;
                    xw_tl = max(xw_tl, r1.z);
                    xw_tr = max(xw_tr, r1.w);
                }
            }

            var yc_bl = 0.0;
            var yc_tl = 0.0;
            var yw_bl = 0.0;
            var yw_tl = 0.0;
            var yc_br = 0.0;
            var yc_tr = 0.0;
            var yw_br = 0.0;
            var yw_tr = 0.0;

            let bw = max(bx1 - bx0, 1.0 / 255.0);
            let vb0 = u32(clamp(floor((x0 - bx0) / bw * 4.0), 0.0, 3.0));
            let vb1 = u32(clamp(floor((x1 - bx0) / bw * 4.0), 0.0, 3.0));
            if vb0 == vb1 {
                let v_entry = band_entry(v_hdr, vb0);
                let v_start = data_base + (v_entry & 0xFFFFu);
                let v_cnt = min(v_entry >> 16u, MAX_CURVES);
                for (var i = 0u; i < v_cnt; i = i + 1u) {
                    let ci = v_start + i;
                    let t = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
                    let max_y = f32(t.w >> 16u) / 65535.0;
                    if max_y <= lo_abs.y {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r0 = compute_coverage_pair(
                        sub_w.y,
                        inv_sub_w.y,
                        vec2<f32>(q0.y - mid.y, x0 - q0.x),
                        vec2<f32>(q1.y - mid.y, x0 - q1.x),
                        vec2<f32>(q2.y - mid.y, x0 - q2.x),
                    );
                    yc_bl += r0.x;
                    yc_tl += r0.y;
                    yw_bl = max(yw_bl, r0.z);
                    yw_tl = max(yw_tl, r0.w);
                    let r1 = compute_coverage_pair(
                        sub_w.y,
                        inv_sub_w.y,
                        vec2<f32>(q0.y - mid.y, x1 - q0.x),
                        vec2<f32>(q1.y - mid.y, x1 - q1.x),
                        vec2<f32>(q2.y - mid.y, x1 - q2.x),
                    );
                    yc_br += r1.x;
                    yc_tr += r1.y;
                    yw_br = max(yw_br, r1.z);
                    yw_tr = max(yw_tr, r1.w);
                }
            } else {
                let v0_entry = band_entry(v_hdr, vb0);
                let v0_start = data_base + (v0_entry & 0xFFFFu);
                let v0_cnt = min(v0_entry >> 16u, MAX_CURVES);
                for (var i = 0u; i < v0_cnt; i = i + 1u) {
                    let ci = v0_start + i;
                    let t = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
                    let max_y = f32(t.w >> 16u) / 65535.0;
                    if max_y <= lo_abs.y {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r0 = compute_coverage_pair(
                        sub_w.y,
                        inv_sub_w.y,
                        vec2<f32>(q0.y - mid.y, x0 - q0.x),
                        vec2<f32>(q1.y - mid.y, x0 - q1.x),
                        vec2<f32>(q2.y - mid.y, x0 - q2.x),
                    );
                    yc_bl += r0.x;
                    yc_tl += r0.y;
                    yw_bl = max(yw_bl, r0.z);
                    yw_tl = max(yw_tl, r0.w);
                }
                let v1_entry = band_entry(v_hdr, vb1);
                let v1_start = data_base + (v1_entry & 0xFFFFu);
                let v1_cnt = min(v1_entry >> 16u, MAX_CURVES);
                for (var i = 0u; i < v1_cnt; i = i + 1u) {
                    let ci = v1_start + i;
                    let t = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
                    let max_y = f32(t.w >> 16u) / 65535.0;
                    if max_y <= lo_abs.y {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r1 = compute_coverage_pair(
                        sub_w.y,
                        inv_sub_w.y,
                        vec2<f32>(q0.y - mid.y, x1 - q0.x),
                        vec2<f32>(q1.y - mid.y, x1 - q1.x),
                        vec2<f32>(q2.y - mid.y, x1 - q2.x),
                    );
                    yc_br += r1.x;
                    yc_tr += r1.y;
                    yw_br = max(yw_br, r1.z);
                    yw_tr = max(yw_tr, r1.w);
                }
            }

            let c_bl = combine_axis(xc_bl, yc_bl, xw_bl, yw_bl);
            let c_br = combine_axis(xc_br, yc_br, xw_br, yw_br);
            let c_tl = combine_axis(xc_tl, yc_tl, xw_tl, yw_tl);
            let c_tr = combine_axis(xc_tr, yc_tr, xw_tr, yw_tr);
            cov = 0.25 * (c_bl + c_br + c_tl + c_tr);
        }
        if is_sprite {
            cov *= f32(in.glyph_meta.w & 0xFFu) / 255.0;
        }
        if (flags & FLAG_TARGET_SRGB) != 0u {
            let text_gamma = select(1.0, draw.color.x, draw.color.x > 0.0);
            cov = apply_text_gamma(cov, in.luma, text_gamma);
        } else if (flags & FLAG_BAKE_SQRT) != 0u {
            cov = sqrt(max(cov, 0.0));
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
