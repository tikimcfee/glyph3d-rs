// glyph_field_derived.wgsl — Unified 4x4 banded 2x2 Lengyel Slug, procedural
// cell-sprite, and sparse color-emoji renderer over 20 B DerivedSlots.
//
// Serves repos, 3D libraries, agent cards, live terminals, and UI text from ONE
// shader, ONE 3-bind-group pipeline layout, and ONE shared @group(1) atlas:
//   - @group(0): Frame / Scene (`camera`, `params`, `groups`, `clip_boxes`)
//   - @group(1): Shared Rebindable Atlas (`glyphmap`, `curves`, `emoji_tex`,
//                `emoji_samp`, `atlas_params`) — ZERO storage buffers (GLES 3.1 safe)
//   - @group(2): Per-Field / Per-Chunk (`instances`, `item_table`, `group_overrides`)
//
// DerivedSlot (20 B, zero dual-meaning bits):
//   w0    x: f32               pen origin X (`item.origin_x` adds unconditionally)
//   w1    row: u32             `row:24 | x_page:8`
//   w2    glyph_and_wrap: u32  `glyph_id:18 | wrap_segment:12 | span_cols_minus_1:2`
//   w3    color: u32           packed sRGB RGBA8 (alpha scales `group_alpha`)
//   w4    item_and_group: u32  `item:20 | override:12`
//
// `glyphmap` (`Rgba32Uint` 2D, 1024 wide):
//   .x = band_start (texel offset into `curves`, or 0 for bitmap/blank)
//   .y = `(curve_count & 0xFFFF) | ((mode & 0xFF) << 16)`
//   .z = `bitcast<u32>(advance_em)` (exact f32 advance in em units)
//   .w = packed u8 tight bbox `[bx0, by0, bx1, by1]` (outlines),
//        `sparse_emoji_idx` / `NO_CELL` (bitmaps), or `sprite_arg` (sprites)
//
// `curves` (`Rgba32Uint` 2D, 1024 wide, 4x4 banded):
//   at `band_start`:
//     +0: 4 H-band headers, +1: 4 V-band headers (`(offset & 0xFFFF) | (count << 16)`)
//     +(2 + i): 1 curve per texel (`[p0x|p0y<<16, p1x|p1y<<16, p2x|p2y<<16, max_x|max_y<<16]`)
//               normalized to [0, 1] (Y UP), sorted by descending max_x / max_y.
//
// Color emoji alpha contract: `emoji_tex` is `Rgba8UnormSrgb` of STRAIGHT-alpha
// cells box-filtered in premultiplied space. Output is PREMULTIPLIED into
// ONE / ONE_MINUS_SRC_ALPHA. Instance RGB never tints emoji; group RGB and
// `group_alpha = gcolor.a * ialpha` apply.

const TEX_W: u32 = 1024u;
const MAX_CURVES: u32 = 512u;
const GROUP_STRIDE: u32 = 6u;

const ITEM_FLAG_HAS_PAGE: u32 = 1u;
const ITEM_FLAG_TOP_ANCHORED: u32 = 2u;
const ITEM_FLAG_ASPECT_EMOJI: u32 = 4u;

const FIELD_FLAG_TARGET_SRGB: u32 = 1u;
const FIELD_FLAG_DEBUG_OVERDRAW: u32 = 2u;
const FIELD_FLAG_BAKE_SQRT: u32 = 4u;

const MODE_OUTLINE: u32 = 0u;
const MODE_BITMAP: u32 = 1u;
const MODE_BLANK: u32 = 2u;
const MODE_SPRITE: u32 = 3u;

const NO_CELL: u32 = 0xFFFFFFFFu;
const OVERDRAW_HEAT: vec4<f32> = vec4<f32>(0.10, 0.035, 0.012, 0.10);

struct DerivedSlot {
    x: f32,
    row: u32,
    glyph_and_wrap: u32,
    color: u32,
    item_and_group: u32,
};

struct ItemParamsGpu {
    line_height: f32,
    origin_y: f32,
    origin_z: f32,
    z_step: f32,
    z_step_lo: f32,
    band_stride_y: f32,
    depth_per_band: f32,
    depth_per_col: f32,
    page_rows: i32,
    pages_wide: i32,
    page_cols: i32,
    scroll_rows: i32,
    flags: u32,
    line_height_lo: f32,
    group: u32,
    origin_x: f32,
    cell_w: f32,
    glyph_h: f32,
    glyph_y_off: f32,
    _pad0: u32,
};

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

@group(2) @binding(0) var<storage, read> instances: array<DerivedSlot>;
@group(2) @binding(1) var<storage, read> item_table: array<ItemParamsGpu>;
@group(2) @binding(2) var<storage, read> group_overrides: array<u32>;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    // rgb = blended sRGB foreground color, a = gcolor.a * ialpha
    @location(0) color_alpha: vec4<f32>,
    @location(1) glyph_uv: vec2<f32>,
    @location(2) world: vec3<f32>,
    // x = band_start, y = curve_count, z = mode, w = extra (bbox / emoji_idx / sprite_arg)
    @location(3) @interpolate(flat) glyph_meta: vec4<u32>,
    @location(4) emoji_uv: vec2<f32>,
    // x = emoji_layer, y = clip_box_id (0 = none, k -> clip_boxes[k - 1])
    @location(5) @interpolate(flat) emoji_layer_clip: vec2<u32>,
    // rgb = group sRGB tint, w = perceptual sRGB foreground luminance
    @location(6) @interpolate(flat) group_rgb_luma: vec4<f32>,
    @location(7) @interpolate(flat) bg_color: vec4<f32>,
};

fn derive_yz(row_lane: u32, wrap_segment: u32, item: ItemParamsGpu) -> vec2<f32> {
    var derived_y = 0.0;
    var derived_z = 0.0;
    let row = row_lane & 0xFFFFFFu;
    let x_page = row_lane >> 24u;

    let depth_steps = -(f32(wrap_segment));
    let z_tail = fma(depth_steps, item.z_step_lo, item.origin_z);
    let z_stepped = fma(depth_steps, item.z_step, z_tail);

    if (item.flags & ITEM_FLAG_HAS_PAGE) != 0u {
        let screen_row = i32(row) - item.scroll_rows;
        var y_page = 0;
        if item.page_rows > 0 && screen_row >= item.page_rows {
            y_page = screen_row / item.page_rows;
        }
        let pages_wide = max(item.pages_wide, 1);
        let band = y_page / pages_wide;
        let row_in_page = f32(screen_row - y_page * item.page_rows);
        let y_tail = fma(-row_in_page, item.line_height_lo, item.origin_y);
        let y_row_folded = fma(-row_in_page, item.line_height, y_tail);
        derived_y = fma(-(f32(band)), item.band_stride_y, y_row_folded);

        let z_banded = fma(f32(band), item.depth_per_band, z_stepped);
        derived_z = fma(f32(x_page), item.depth_per_col, z_banded);
    } else {
        let screen_row = f32(i32(row) - item.scroll_rows);
        let y_tail = fma(-screen_row, item.line_height_lo, item.origin_y);
        derived_y = fma(-screen_row, item.line_height, y_tail);
        derived_z = z_stepped;
    }

    return vec2<f32>(derived_y, derived_z);
}

fn rotate_quat(q: vec4<f32>, v: vec3<f32>) -> vec3<f32> {
    let qc = cross(q.xyz, v) + v * q.w;
    return v + 2.0 * cross(q.xyz, qc);
}

fn vs_glyph_core(
    vi: u32,
    inst: DerivedSlot,
    item: ItemParamsGpu,
    gpos: vec4<f32>,
    gquat: vec4<f32>,
    gcolor: vec4<f32>,
    gscale: vec4<f32>,
    gclip: vec4<f32>,
    gbg: vec4<f32>,
    group_valid: bool,
) -> VsOut {
    var corners = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[vi];

    let glyph_id = inst.glyph_and_wrap & 0x3FFFFu;
    let wrap_segment = (inst.glyph_and_wrap >> 18u) & 0xFFFu;
    let span_cols = ((inst.glyph_and_wrap >> 30u) & 0x3u) + 1u;

    let yz = derive_yz(inst.row, wrap_segment, item);
    let inst_pos = vec3<f32>(item.origin_x + inst.x, yz.x, yz.y);

    var info = vec4<u32>(0u);
    if glyph_id != 0u {
        let gid = i32(glyph_id);
        info = textureLoad(glyphmap, vec2<i32>(gid % i32(TEX_W), gid / i32(TEX_W)), 0);
    }
    let band_start = info.x;
    let curve_count = info.y & 0xFFFFu;
    let mode = (info.y >> 16u) & 0xFFu;
    let advance = bitcast<f32>(info.z);
    let extra = info.w;

    let top_anchored = (item.flags & ITEM_FLAG_TOP_ANCHORED) != 0u;
    let aspect_emoji = (item.flags & ITEM_FLAG_ASPECT_EMOJI) != 0u;
    let is_outline = mode == MODE_OUTLINE;
    let is_bitmap = mode == MODE_BITMAP;
    let is_sprite = mode == MODE_SPRITE;

    var x_left = inst_pos.x;
    var y_bottom = select(
        inst_pos.y - 0.5 * item.glyph_h,
        inst_pos.y - item.glyph_y_off - item.glyph_h,
        top_anchored,
    );
    var quad_w = select(advance * item.glyph_h, f32(span_cols) * item.cell_w, item.cell_w > 0.0);
    var quad_h = item.glyph_h;

    if is_sprite {
        quad_h = item.line_height;
        y_bottom = select(
            inst_pos.y - 0.5 * item.line_height,
            inst_pos.y - item.line_height,
            top_anchored,
        );
    } else if is_bitmap {
        if aspect_emoji && atlas_params.cell_size.x > 0u && atlas_params.cell_size.y > 0u {
            let e_aspect = f32(atlas_params.cell_size.x) / f32(atlas_params.cell_size.y);
            let box_h = item.line_height;
            let box_w = select(
                item.glyph_h * e_aspect,
                f32(span_cols) * item.cell_w,
                item.cell_w > 0.0,
            );
            let box_y_bot = select(inst_pos.y - 0.5 * box_h, inst_pos.y - box_h, top_anchored);
            if box_w / max(box_h, 1e-6) > e_aspect {
                quad_h = box_h;
                quad_w = box_h * e_aspect;
            } else {
                quad_w = box_w;
                quad_h = box_w / e_aspect;
            }
            x_left = inst_pos.x + 0.5 * (box_w - quad_w);
            y_bottom = box_y_bot + 0.5 * (box_h - quad_h);
        } else {
            quad_w = item.glyph_h;
            quad_h = item.glyph_h;
            y_bottom = select(inst_pos.y - 0.5 * quad_h, inst_pos.y - quad_h, top_anchored);
        }
    }

    // Tight outline bounding-box quad cropping cuts empty ascender/descender/sidebearing
    // fragment area by ~50-65%. Skipped when bg_color is active (fills whole cell) or
    // when Greeking could engage (Greeking bar spans [0..1] x [0.20..0.75]).
    var u0 = 0.0;
    var u1 = 1.0;
    var v0 = 0.0;
    var v1 = 1.0;
    if is_outline && curve_count > 0u && extra != 0u && gbg.a <= 0.0 {
        let bx0 = f32(extra & 0xFFu) / 255.0;
        let by0 = f32((extra >> 8u) & 0xFFu) / 255.0;
        let bx1 = f32((extra >> 16u) & 0xFFu) / 255.0;
        let by1 = f32((extra >> 24u) & 0xFFu) / 255.0;
        if bx1 > bx0 && by1 > by0 {
            let center_local = vec3<f32>(x_left + 0.5 * quad_w, y_bottom + 0.5 * quad_h, inst_pos.z) * gscale.xyz;
            let center_world = rotate_quat(gquat, center_local) + gpos.xyz;
            let center_clip = camera.view_proj * vec4<f32>(center_world, 1.0);
            var cell_px = vec2<f32>(16.0, 16.0);
            var can_crop = params.greek_mode == 0u;
            if camera.viewport.x > 0.0 && camera.viewport.y > 0.0 && abs(center_clip.w) > 1e-4 {
                let ru = rotate_quat(gquat, vec3<f32>(quad_w, 0.0, 0.0) * gscale.xyz);
                let rv = rotate_quat(gquat, vec3<f32>(0.0, quad_h, 0.0) * gscale.xyz);
                let cu = camera.view_proj * vec4<f32>(ru, 0.0);
                let cv = camera.view_proj * vec4<f32>(rv, 0.0);
                let inv_w = 1.0 / abs(center_clip.w);
                cell_px = vec2<f32>(
                    length(cu.xy * inv_w * camera.viewport * 0.5),
                    length(cv.xy * inv_w * camera.viewport * 0.5),
                );
                if params.greek_mode == 0u || cell_px.y > params.greek_onset_px * 1.25 {
                    can_crop = true;
                }
            }
            if can_crop {
                let softness = select(1.0, params.text_softness, params.text_softness > 0.0);
                let pad = clamp(
                    vec2<f32>(0.5 * softness + 0.75) / max(cell_px, vec2<f32>(1.0)),
                    vec2<f32>(0.06),
                    vec2<f32>(0.5),
                );
                u0 = clamp(bx0 - pad.x, 0.0, 1.0);
                u1 = clamp(bx1 + pad.x, u0, 1.0);
                v0 = clamp(by0 - pad.y, 0.0, 1.0);
                v1 = clamp(by1 + pad.y, v0, 1.0);
            }
        }
    }

    let uv = vec2<f32>(mix(u0, u1, c.x), mix(v0, v1, c.y));
    let aligned = vec3<f32>(x_left + uv.x * quad_w, y_bottom + uv.y * quad_h, inst_pos.z);

    // World = rotate(quat, aligned * groupScale) + groupOffset (T·R·S).
    let local = aligned * gscale.xyz;
    let posed = rotate_quat(gquat, local);
    let world = posed + gpos.xyz;
    var clip = camera.view_proj * vec4<f32>(world, 1.0);

    let icolor = vec3<f32>(
        f32(inst.color & 0xFFu),
        f32((inst.color >> 8u) & 0xFFu),
        f32((inst.color >> 16u) & 0xFFu),
    ) / 255.0;
    let ialpha = f32((inst.color >> 24u) & 0xFFu) / 255.0;
    let group_alpha = gcolor.a * ialpha;
    let base_color = icolor * gcolor.rgb;
    let blended = base_color + (gcolor.rgb - base_color) * gscale.w;

    var emoji_uv = vec2<f32>(0.0);
    var emoji_layer = 0u;
    var out_mode = mode;
    let total_emoji_slots = atlas_params.cols * atlas_params.rows * atlas_params.layers;
    if is_bitmap {
        if extra != NO_CELL && extra < total_emoji_slots {
            let per_layer = atlas_params.cols * atlas_params.rows;
            emoji_layer = extra / per_layer;
            let r = extra % per_layer;
            let cell_xy = vec2<f32>(
                f32(r % atlas_params.cols),
                f32(r / atlas_params.cols),
            ) * vec2<f32>(atlas_params.cell_size);
            let inset = vec2<f32>(0.5);
            let span = vec2<f32>(atlas_params.cell_size) - vec2<f32>(1.0);
            let t = vec2<f32>(uv.x, 1.0 - uv.y);
            emoji_uv = (cell_xy + inset + t * span) / max(atlas_params.layer_size, vec2<f32>(1.0));
        } else {
            out_mode = MODE_BLANK;
        }
    }

    // Vertex culls → degenerate to outside-NDC.
    let empty_glyph = glyph_id == 0u
        || out_mode == MODE_BLANK
        || (is_outline && curve_count == 0u && gbg.a <= 0.0)
        || (is_sprite && curve_count == 0u)
        || quad_w <= 0.0
        || quad_h <= 0.0;
    let bad_group = !group_valid || gcolor.a <= 0.01 || ialpha <= 0.0;
    let y_clipped = gclip.z > 0.5 && (inst_pos.y > gclip.x || inst_pos.y < gclip.y);
    if empty_glyph || bad_group || y_clipped {
        clip = vec4<f32>(2.0, 2.0, 2.0, 1.0);
    }

    let clip_box_id = u32(max(gclip.w, 0.0) + 0.5);
    let luma = dot(blended, vec3<f32>(0.2126, 0.7152, 0.0722));

    var out: VsOut;
    out.clip = clip;
    out.color_alpha = vec4<f32>(blended, group_alpha);
    out.glyph_uv = uv;
    out.world = world;
    out.glyph_meta = vec4<u32>(band_start, curve_count, out_mode, extra);
    out.emoji_uv = emoji_uv;
    out.emoji_layer_clip = vec2<u32>(emoji_layer, clip_box_id);
    out.group_rgb_luma = vec4<f32>(gcolor.rgb, luma);
    out.bg_color = gbg;
    return out;
}

@vertex
fn vs_main(
    @builtin(vertex_index) vi: u32,
    @builtin(instance_index) ii: u32,
) -> VsOut {
    let inst = instances[ii];
    let item_idx = inst.item_and_group & 0xFFFFFu;
    let override_idx = inst.item_and_group >> 20u;
    let item = item_table[item_idx];
    var group_id = item.group;
    if override_idx != 0u {
        group_id = group_overrides[override_idx];
    }
    let group_valid = group_id < params.max_groups;
    let grow = min(group_id, max(params.max_groups, 1u) - 1u);
    let gbase = grow * GROUP_STRIDE;
    let gpos = groups[gbase];
    let gquat = groups[gbase + 1u];
    let gcolor = groups[gbase + 2u];
    let gscale = groups[gbase + 3u];
    let gclip = groups[gbase + 4u];
    let gbg = groups[gbase + 5u];
    return vs_glyph_core(vi, inst, item, gpos, gquat, gcolor, gscale, gclip, gbg, group_valid);
}

fn srgb_channel_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn linear_channel_to_srgb(c: f32) -> f32 {
    let v = max(c, 0.0);
    if v <= 0.0031308 {
        return v * 12.92;
    }
    return 1.055 * pow(v, 1.0 / 2.4) - 0.055;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_channel_to_linear(c.x),
        srgb_channel_to_linear(c.y),
        srgb_channel_to_linear(c.z),
    );
}

fn linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_channel_to_srgb(c.x),
        linear_channel_to_srgb(c.y),
        linear_channel_to_srgb(c.z),
    );
}

fn srgb_to_output(c: vec3<f32>) -> vec3<f32> {
    if (params.flags & FIELD_FLAG_TARGET_SRGB) != 0u {
        return srgb_to_linear(c);
    }
    return c;
}

// Analytic quadratic Bezier coverage along the +X ray for two adjacent sub-boxes
// `[-sub_w, 0]` (left/bottom) and `[0, +sub_w]` (right/top) around `mid`
// (Eric Lengyel's axis-weighted Slug formulation, with optional zoom-out `dilate`).
fn compute_coverage_pair(
    sub_w: f32,
    inv_sub_w: f32,
    dilate: f32,
    p0: vec2<f32>,
    p1: vec2<f32>,
    p2: vec2<f32>,
) -> vec4<f32> {
    let all_above = p0.y > 0.0 && p1.y > 0.0 && p2.y > 0.0;
    let all_below = p0.y < 0.0 && p1.y < 0.0 && p2.y < 0.0;
    let min_x = -(sub_w * (1.0 + dilate));
    let all_left = p0.x <= min_x && p1.x <= min_x && p2.x <= min_x;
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
            let ua = clamp(s + 1.0 + dilate, 0.0, 1.0);
            let ub = clamp(s + dilate, 0.0, 1.0);
            cov_a += ua;
            cov_b += ub;
            wgt_a = max(wgt_a, 1.0 - abs(2.0 * ua - 1.0));
            wgt_b = max(wgt_b, 1.0 - abs(2.0 * ub - 1.0));
        }
        if t1 >= 0.0 && t1 < 1.0 {
            let x = (a.x * t1 - 2.0 * b.x) * t1 + c.x;
            let s = x * inv_sub_w;
            let ua = clamp(s + 1.0 - dilate, 0.0, 1.0);
            let ub = clamp(s - dilate, 0.0, 1.0);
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
    // Luminance-aware perceptual gamma (`linear-corrected`): bright foregrounds soften
    // linear-blending glare (`gamma > 1`); dark foregrounds invert the exponent so dark
    // strokes keep crisp optical weight.
    let polarity = clamp(2.0 * luma - 0.65, -1.0, 1.0);
    let eff_gamma = pow(gamma, polarity);
    return pow(cov, eff_gamma);
}

fn fs_glyph_core(in: VsOut, fw: vec2<f32>, clip_discard: bool) -> vec4<f32> {
    let mode = in.glyph_meta.z;
    let curve_start = in.glyph_meta.x;
    let curve_count = in.glyph_meta.y;
    let extra = in.glyph_meta.w;

    // Color emoji: sample before any discard to keep implicit derivatives uniform.
    if mode == MODE_BITMAP {
        let s = textureSample(emoji_tex, emoji_samp, in.emoji_uv, in.emoji_layer_clip.x);
        if clip_discard {
            discard;
        }
        let alpha = s.a * in.color_alpha.a;
        if alpha <= 1.0 / 1024.0 {
            discard;
        }
        if (params.flags & FIELD_FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        var rgb: vec3<f32>;
        if (params.flags & FIELD_FLAG_TARGET_SRGB) != 0u {
            rgb = s.rgb * srgb_to_linear(in.group_rgb_luma.rgb) * alpha;
        } else {
            rgb = linear_to_srgb(s.rgb) * in.group_rgb_luma.rgb * alpha;
        }
        return vec4<f32>(rgb, alpha);
    }

    if clip_discard || mode == MODE_BLANK {
        discard;
    }

    if curve_count == 0u && in.bg_color.a <= 0.0 {
        discard;
    }

    let is_sprite = mode == MODE_SPRITE;
    let em_px = 1.0 / max(fw.y, 1e-4);
    var greek = 0.0;
    if !is_sprite && curve_count > 0u && params.greek_mode != 0u {
        if params.greek_mode == 1u {
            let onset = params.greek_onset_px;
            let full = onset * 0.45;
            let t = clamp((onset - em_px) / max(onset - full, 0.01), 0.0, 1.0);
            greek = t * t * (3.0 - 2.0 * t);
        } else if params.greek_mode == 2u {
            if em_px <= params.greek_onset_px {
                greek = 1.0;
            }
        }
    }

    var cov = 0.0;
    if greek < 1.0 && curve_count > 0u {
        let softness = select(1.0, params.text_softness, params.text_softness > 0.0);
        var min_m = 0.0;
        if !is_sprite && params.min_hi > params.min_lo {
            let fw_max = max(fw.x, fw.y);
            min_m = clamp((fw_max - params.min_lo) / (params.min_hi - params.min_lo), 0.0, 1.0);
            min_m = min_m * min_m * (3.0 - 2.0 * min_m);
        }
        let dilate = select(min_m * params.dilate_px, 0.0, is_sprite);
        let eff_fw = select(fw * softness * (1.0 + min_m * params.soften), fw, is_sprite);

        var lo_abs = in.glyph_uv - 0.5 * eff_fw;
        var hi = in.glyph_uv + 0.5 * eff_fw;
        if is_sprite {
            lo_abs = max(lo_abs, vec2<f32>(0.0));
            hi = min(hi, vec2<f32>(1.0));
        }
        let mid = 0.5 * (lo_abs + hi);
        let sub_w = max(0.5 * (hi - lo_abs), vec2<f32>(1e-6));
        let inv_sub_w = vec2<f32>(1.0) / sub_w;
        let early_lo = lo_abs - dilate * sub_w;
        let early_hi = hi + dilate * sub_w;

        // 4x4 banded Slug (16 B / 1 texel per curve, descending max_x/max_y early-out).
        let bbox_packed = select(extra, 0xFFFF0000u, is_sprite || extra == 0u);
        let bx0 = f32(bbox_packed & 0xFFu) / 255.0;
        let by0 = f32((bbox_packed >> 8u) & 0xFFu) / 255.0;
        let bx1 = f32((bbox_packed >> 16u) & 0xFFu) / 255.0;
        let by1 = f32((bbox_packed >> 24u) & 0xFFu) / 255.0;

        if early_hi.x >= bx0 && early_lo.x <= bx1 && early_hi.y >= by0 && early_lo.y <= by1 {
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
                    if max_x <= early_lo.x {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r0 = compute_coverage_pair(
                        sub_w.x,
                        inv_sub_w.x,
                        dilate,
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
                        dilate,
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
                    if max_x <= early_lo.x {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r0 = compute_coverage_pair(
                        sub_w.x,
                        inv_sub_w.x,
                        dilate,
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
                    if max_x <= early_lo.x {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r1 = compute_coverage_pair(
                        sub_w.x,
                        inv_sub_w.x,
                        dilate,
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
                    if max_y <= early_lo.y {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r0 = compute_coverage_pair(
                        sub_w.y,
                        inv_sub_w.y,
                        dilate,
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
                        dilate,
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
                    if max_y <= early_lo.y {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r0 = compute_coverage_pair(
                        sub_w.y,
                        inv_sub_w.y,
                        dilate,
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
                    if max_y <= early_lo.y {
                        break;
                    }
                    let q0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0;
                    let q1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0;
                    let q2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0;
                    let r1 = compute_coverage_pair(
                        sub_w.y,
                        inv_sub_w.y,
                        dilate,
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
            cov *= f32(extra & 0xFFu) / 255.0;
        }
    }

    if greek > 0.0 && !is_sprite && curve_count > 0u {
        let dy = max(fw.y, 1e-4);
        let y_cov = clamp((in.glyph_uv.y - 0.20) / dy + 0.5, 0.0, 1.0)
                  - clamp((in.glyph_uv.y - 0.75) / dy + 0.5, 0.0, 1.0);
        let dx = max(fw.x, 1e-4);
        let x_cov = clamp((in.glyph_uv.x - 0.0) / dx + 0.5, 0.0, 1.0)
                  - clamp((in.glyph_uv.x - 1.0) / dx + 0.5, 0.0, 1.0);
        let bar_cov = clamp(x_cov * y_cov, 0.0, 1.0);
        cov = mix(cov, bar_cov, greek);
    }

    if (params.flags & FIELD_FLAG_TARGET_SRGB) != 0u {
        let text_gamma = select(1.0, params.text_gamma, params.text_gamma > 0.0);
        cov = apply_text_gamma(cov, in.group_rgb_luma.w, text_gamma);
    } else if (params.flags & FIELD_FLAG_BAKE_SQRT) != 0u {
        cov = sqrt(max(cov, 0.0));
    }

    let fg_alpha = cov * in.color_alpha.a;
    let bg_alpha = in.bg_color.a * in.color_alpha.a;

    if fg_alpha <= 1.0 / 1024.0 && bg_alpha <= 1.0 / 1024.0 {
        discard;
    }

    if (params.flags & FIELD_FLAG_DEBUG_OVERDRAW) != 0u {
        return OVERDRAW_HEAT;
    }

    let fg_rgb = srgb_to_output(in.color_alpha.rgb) * fg_alpha;
    let bg_rgb = srgb_to_output(in.bg_color.rgb) * bg_alpha;

    let out_alpha = fg_alpha + bg_alpha * (1.0 - fg_alpha);
    let out_rgb = fg_rgb + bg_rgb * (1.0 - fg_alpha);

    return vec4<f32>(out_rgb, out_alpha);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // Isotropic Euclidean pixel footprint in glyph-cell units, taken first in uniform control flow.
    let dux = dpdx(in.glyph_uv);
    let duy = dpdy(in.glyph_uv);
    let fw = max(
        vec2<f32>(length(vec2<f32>(dux.x, duy.x)), length(vec2<f32>(dux.y, duy.y))),
        vec2<f32>(1e-6),
    );

    var clip_discard = false;
    let clip_id = in.emoji_layer_clip.y;
    if clip_id > 0u {
        let u = (clip_boxes[clip_id - 1u] * vec4<f32>(in.world, 1.0)).xyz;
        clip_discard = any(abs(u) > vec3<f32>(1.0));
    }

    return fs_glyph_core(in, fw, clip_discard);
}
