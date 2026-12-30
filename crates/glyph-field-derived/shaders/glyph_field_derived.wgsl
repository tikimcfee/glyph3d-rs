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
// DerivedSlot (20 B):
//   w0    x: f32               pen origin X (`item.origin_x` adds unconditionally)
//   w1    row: u32             `row:24 | x_page:8`
//   w2    glyph_and_wrap: u32  `glyph_id:18 | payload:14`
//                              - grid/repo: `wrap_segment:12 | span_cols_minus_1:2`
//                              - shaped (`ITEM_FLAG_SHAPED`): `vertical_offset_fp14:14`
//   w3    color: u32           packed sRGB RGBA8 (alpha scales `group_alpha`)
//   w4    item_and_group: u32  `item:20 | override:12`
//
// `glyphmap` (`Rgba32Uint` 2D, 1024 wide):
//   .x = band_start (texel offset into `curves`, or 0 for bitmap/blank)
//   .y = `(curve_count & 0xFFFF) | ((mode & 0xFF) << 16)`
//   .z = `bitcast<u32>(advance_em)` (exact f32 advance in em units)
//   .w = packed u8 tight bbox `[bx0, by0, bx1, by1]` (outlines),
//        `sparse_emoji_idx` / `NO_CELL` (bitmaps), `sprite_arg` (sprites),
//        or `0xFFFF0000` full hull bbox (ink outlines)
//
// `curves` (`Rgba32Uint` 2D, 1024 wide, 4x4 banded):
//   for MODE_OUTLINE (0) / MODE_SPRITE (3) at `band_start`:
//     +0: 4 H-band headers, +1: 4 V-band headers (`(offset & 0xFFFF) | (count << 16)`)
//     +(2 + i): 1 curve per texel (`[p0x|p0y<<16, p1x|p1y<<16, p2x|p2y<<16, max_x|max_y<<16]`)
//               normalized to [0, 1] (Y UP), sorted by descending max_x / max_y.
//   for MODE_INK (4) at `band_start`:
//     +0: inline ink bounds `[ink_origin_x_em, ink_origin_y_em, ink_width_em, ink_height_em]`
//         as `bitcast<u32>(f32)` in shared em units (`font_units / upem`) relative to `(pen_x, baseline)`
//     +1: 4 H-band headers, +2: 4 V-band headers
//     +(3 + i): 1 curve per texel normalized tightly to the glyph's control-point hull `[0, 1]^2`.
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
const ITEM_FLAG_SHAPED: u32 = 8u;

const FIELD_FLAG_TARGET_SRGB: u32 = 1u;
const FIELD_FLAG_DEBUG_OVERDRAW: u32 = 2u;
const FIELD_FLAG_BAKE_SQRT: u32 = 4u;

const MODE_OUTLINE: u32 = 0u;
const MODE_BITMAP: u32 = 1u;
const MODE_BLANK: u32 = 2u;
const MODE_SPRITE: u32 = 3u;
const MODE_INK: u32 = 4u;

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
    // rgb = output-space group tint (for MODE_BITMAP), w = precomputed eff_gamma
    @location(6) @interpolate(flat) group_rgb_gamma: vec4<f32>,
    // rgb = output-space background color (0 if bg.a <= 0), a = bg alpha
    @location(7) @interpolate(flat) bg_color: vec4<f32>,
    // (ink_width_em, ink_height_em) for MODE_INK so fragment em-space footprint is uniform; (1, 1) otherwise
    @location(8) @interpolate(flat) ink_scale_em: vec2<f32>,
};

struct UnpackedSlotWord {
    glyph_id: u32,
    wrap_segment: u32,
    span_cols: u32,
    vertical_offset_em: f32,
};

// Decode a finite IEEE-754 binary16 bit pattern packed in bits 18..31 (`fp14`: 1 sign,
// 5 exp, 8 mantissa; equivalent to `unpack2x16float((w2 & 0xFFFC0000u) >> 16u).x`) using
// pure u32/bitcast arithmetic so strict `naga::valid::Capabilities::empty()` (GLES 3.1 and
// Mesa llvmpipe without `SHADER_F16`) validates with zero optional shader capabilities.
fn decode_fp14_to_f32(glyph_and_wrap: u32) -> f32 {
    let half_bits = (glyph_and_wrap & 0xFFFC0000u) >> 16u;
    let sign_bit = (half_bits & 0x8000u) << 16u;
    let exponent = (half_bits >> 10u) & 0x1Fu;
    let mantissa = half_bits & 0x03FFu;
    if exponent == 0u {
        // Zero or binary16 subnormal: (-1)^sign * mantissa * 2^-24 (exact normal f32).
        let magnitude = f32(mantissa) * bitcast<f32>(0x33800000u);
        return select(magnitude, -magnitude, sign_bit != 0u);
    }
    if exponent == 31u {
        return 0.0;
    }
    // Normal IEEE-754 binary16 -> binary32: exponent bias 15 -> 127 (+112), mantissa << 13.
    return bitcast<f32>(sign_bit | ((exponent + 112u) << 23u) | (mantissa << 13u));
}

fn unpack_slot_w2(glyph_and_wrap: u32, is_shaped: bool) -> UnpackedSlotWord {
    let glyph_id = glyph_and_wrap & 0x3FFFFu;
    if is_shaped {
        let vertical_offset_em = decode_fp14_to_f32(glyph_and_wrap);
        return UnpackedSlotWord(glyph_id, 0u, 1u, vertical_offset_em);
    }
    let wrap_segment = (glyph_and_wrap >> 18u) & 0xFFFu;
    let span_cols = ((glyph_and_wrap >> 30u) & 0x3u) + 1u;
    return UnpackedSlotWord(glyph_id, wrap_segment, span_cols, 0.0);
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

fn empty_vs_out() -> VsOut {
    var out: VsOut;
    out.clip = vec4<f32>(2.0, 2.0, 2.0, 1.0);
    return out;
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
    let is_shaped = (item.flags & ITEM_FLAG_SHAPED) != 0u;
    let unpacked_slot = unpack_slot_w2(inst.glyph_and_wrap, is_shaped);
    let glyph_id = unpacked_slot.glyph_id;
    let color_a_u8 = (inst.color >> 24u) & 0xFFu;
    if glyph_id == 0u || !group_valid || gcolor.a <= 0.01 || color_a_u8 == 0u {
        return empty_vs_out();
    }

    let gid = i32(glyph_id);
    let info = textureLoad(glyphmap, vec2<i32>(gid % i32(TEX_W), gid / i32(TEX_W)), 0);
    let band_start = info.x;
    let curve_count = info.y & 0xFFFFu;
    let mode = (info.y >> 16u) & 0xFFu;
    let advance = bitcast<f32>(info.z);
    let extra = info.w;

    let is_outline = mode == MODE_OUTLINE;
    let is_bitmap = mode == MODE_BITMAP;
    let is_sprite = mode == MODE_SPRITE;
    let is_ink = mode == MODE_INK;
    let total_emoji_slots = atlas_params.cols * atlas_params.rows * atlas_params.layers;

    // Early cull for blank glyphs, empty-outline spaces (when no cell background is active),
    // empty ink outlines, empty sprites, and unbacked bitmap cells: skips derive_yz, transforms,
    // and color math.
    if mode == MODE_BLANK
        || (is_outline && curve_count == 0u && gbg.a <= 0.0)
        || (is_ink && curve_count == 0u)
        || (is_sprite && curve_count == 0u)
        || (is_bitmap && (extra == NO_CELL || extra >= total_emoji_slots))
    {
        return empty_vs_out();
    }

    let wrap_segment = unpacked_slot.wrap_segment;
    let span_cols = unpacked_slot.span_cols;
    let vertical_offset_em = unpacked_slot.vertical_offset_em;

    let yz = derive_yz(inst.row, wrap_segment, item);
    let inst_pos = vec3<f32>(item.origin_x + inst.x, yz.x, yz.y);

    if gclip.z > 0.5 && (inst_pos.y > gclip.x || inst_pos.y < gclip.y) {
        return empty_vs_out();
    }

    let top_anchored = (item.flags & ITEM_FLAG_TOP_ANCHORED) != 0u;
    let aspect_emoji = (item.flags & ITEM_FLAG_ASPECT_EMOJI) != 0u;

    var x_left = inst_pos.x;
    var y_bottom = select(
        inst_pos.y - 0.5 * item.glyph_h,
        inst_pos.y - item.glyph_y_off - item.glyph_h,
        top_anchored,
    );
    var quad_w = select(advance * item.glyph_h, f32(span_cols) * item.cell_w, item.cell_w > 0.0);
    var quad_h = item.glyph_h;
    var band_start_for_fragment = band_start;
    var ink_scale_em = vec2<f32>(1.0, 1.0);

    if is_ink {
        // Strictly behind `if is_ink` so MODE_OUTLINE/MODE_SPRITE/MODE_BITMAP take zero extra fetches.
        let ink_header = textureLoad(
            curves,
            vec2<i32>(i32(band_start % TEX_W), i32(band_start / TEX_W)),
            0,
        );
        let ink_origin_x_em = bitcast<f32>(ink_header.x);
        let ink_origin_y_em = bitcast<f32>(ink_header.y);
        let ink_width_em = bitcast<f32>(ink_header.z);
        let ink_height_em = bitcast<f32>(ink_header.w);
        let em_size = item.glyph_h;
        let baseline_y = inst_pos.y - item.glyph_y_off;
        x_left = inst_pos.x + ink_origin_x_em * em_size;
        y_bottom = baseline_y + (vertical_offset_em + ink_origin_y_em) * em_size;
        quad_w = ink_width_em * em_size;
        quad_h = ink_height_em * em_size;
        band_start_for_fragment = band_start + 1u;
        ink_scale_em = vec2<f32>(ink_width_em, ink_height_em);
    } else if is_sprite {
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
        if is_shaped {
            y_bottom += vertical_offset_em * item.glyph_h;
        }
    }

    if quad_w <= 0.0 || quad_h <= 0.0 {
        return empty_vs_out();
    }

    let sx = quad_w * gscale.x;
    let sy = quad_h * gscale.y;
    let is_ident_quat = all(gquat == vec4<f32>(0.0, 0.0, 0.0, 1.0));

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
            var cell_px = vec2<f32>(16.0, 16.0);
            var can_crop = params.greek_mode == 0u;
            if camera.viewport.x > 0.0 && camera.viewport.y > 0.0 {
                let center_local = vec3<f32>(
                    x_left + 0.5 * quad_w,
                    y_bottom + 0.5 * quad_h,
                    inst_pos.z,
                ) * gscale.xyz;
                let center_world = select(
                    rotate_quat(gquat, center_local),
                    center_local,
                    is_ident_quat,
                ) + gpos.xyz;
                let center_w = abs(
                    camera.view_proj[0].w * center_world.x
                    + camera.view_proj[1].w * center_world.y
                    + camera.view_proj[2].w * center_world.z
                    + camera.view_proj[3].w,
                );
                if center_w > 1e-4 {
                    let inv_w = 1.0 / center_w;
                    var cv_xy: vec2<f32>;
                    if is_ident_quat {
                        cv_xy = camera.view_proj[1].xy * sy;
                    } else {
                        let rv = rotate_quat(gquat, vec3<f32>(0.0, sy, 0.0));
                        cv_xy = (camera.view_proj * vec4<f32>(rv, 0.0)).xy;
                    }
                    let vy = cv_xy * inv_w * camera.viewport * 0.5;
                    let py_sq = dot(vy, vy);
                    let thresh = params.greek_onset_px * 1.25;
                    if params.greek_mode == 0u || py_sq > thresh * thresh {
                        can_crop = true;
                        var cu_xy: vec2<f32>;
                        if is_ident_quat {
                            cu_xy = camera.view_proj[0].xy * sx;
                        } else {
                            let ru = rotate_quat(gquat, vec3<f32>(sx, 0.0, 0.0));
                            cu_xy = (camera.view_proj * vec4<f32>(ru, 0.0)).xy;
                        }
                        let vx = cu_xy * inv_w * camera.viewport * 0.5;
                        cell_px = vec2<f32>(length(vx), sqrt(py_sq));
                    }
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
    } else if is_ink {
        // Dilate the ink-hull quad outward by screen-space AA + minification margin while
        // extending `uv` outside [0, 1] to match, so AA ramps and minification stroke widening
        // never clip at the control-point hull boundary. `quad_w` and `quad_h` remain un-dilated
        // so `Footprint::Analytic`'s projective Jacobian stays exact across the dilated apron.
        let softness = select(1.0, params.text_softness, params.text_softness > 0.0);
        let max_soften = select(0.0, max(params.soften, 0.0), params.min_hi > params.min_lo);
        let max_dilate = select(0.0, max(params.dilate_px, 0.0), params.min_hi > params.min_lo);
        let dilation_margin_px = 0.5 * softness * (1.0 + max_soften) * (1.0 + max_dilate) + 1.0;
        var dilation_uv = vec2<f32>(0.125, 0.125);
        if camera.viewport.x > 0.0 && camera.viewport.y > 0.0 {
            let center_local = vec3<f32>(
                x_left + 0.5 * quad_w,
                y_bottom + 0.5 * quad_h,
                inst_pos.z,
            ) * gscale.xyz;
            let center_world = select(
                rotate_quat(gquat, center_local),
                center_local,
                is_ident_quat,
            ) + gpos.xyz;
            let center_clip = camera.view_proj * vec4<f32>(center_world, 1.0);
            let center_w = abs(center_clip.w);
            if center_w > 1e-4 {
                let inverse_center_w = 1.0 / center_w;
                let center_ndc = center_clip.xy / center_clip.w;
                var clip_derivative_u: vec4<f32>;
                var clip_derivative_v: vec4<f32>;
                if is_ident_quat {
                    clip_derivative_u = camera.view_proj[0] * sx;
                    clip_derivative_v = camera.view_proj[1] * sy;
                } else {
                    let rotated_u = rotate_quat(gquat, vec3<f32>(sx, 0.0, 0.0));
                    let rotated_v = rotate_quat(gquat, vec3<f32>(0.0, sy, 0.0));
                    clip_derivative_u = camera.view_proj * vec4<f32>(rotated_u, 0.0);
                    clip_derivative_v = camera.view_proj * vec4<f32>(rotated_v, 0.0);
                }
                let ndc_derivative_u = (clip_derivative_u.xy - center_ndc * clip_derivative_u.w) * inverse_center_w;
                let ndc_derivative_v = (clip_derivative_v.xy - center_ndc * clip_derivative_v.w) * inverse_center_w;
                let ink_pixels = vec2<f32>(
                    length(ndc_derivative_u * camera.viewport * 0.5),
                    length(ndc_derivative_v * camera.viewport * 0.5),
                );
                dilation_uv = clamp(
                    vec2<f32>(dilation_margin_px) / max(ink_pixels, vec2<f32>(0.25)),
                    vec2<f32>(1e-4),
                    vec2<f32>(16.0),
                );
            }
        }
        u0 = -dilation_uv.x;
        u1 = 1.0 + dilation_uv.x;
        v0 = -dilation_uv.y;
        v1 = 1.0 + dilation_uv.y;
    }

    var corners = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[vi];
    let uv = vec2<f32>(mix(u0, u1, c.x), mix(v0, v1, c.y));
    let aligned = vec3<f32>(x_left + uv.x * quad_w, y_bottom + uv.y * quad_h, inst_pos.z);
    let local = aligned * gscale.xyz;
    let world = select(rotate_quat(gquat, local), local, is_ident_quat) + gpos.xyz;
    let clip = camera.view_proj * vec4<f32>(world, 1.0);

    let ialpha = f32(color_a_u8) / 255.0;
    let group_alpha = gcolor.a * ialpha;

    var emoji_uv = vec2<f32>(0.0);
    var emoji_layer = 0u;
    var fg_out = vec3<f32>(0.0);
    var group_rgb_out = vec3<f32>(0.0);
    var eff_gamma = 1.0;

    if is_bitmap {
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
        group_rgb_out = srgb_to_output(gcolor.rgb);
    } else {
        let icolor = vec3<f32>(
            f32(inst.color & 0xFFu),
            f32((inst.color >> 8u) & 0xFFu),
            f32((inst.color >> 16u) & 0xFFu),
        ) / 255.0;
        let base_color = icolor * gcolor.rgb;
        let blended = base_color + (gcolor.rgb - base_color) * gscale.w;
        fg_out = blended;
        let text_gamma = select(1.0, params.text_gamma, params.text_gamma > 0.0);
        if (params.flags & FIELD_FLAG_TARGET_SRGB) != 0u && abs(text_gamma - 1.0) > 1e-4 {
            let luma = dot(blended, vec3<f32>(0.2126, 0.7152, 0.0722));
            let polarity = clamp(2.0 * luma - 0.65, -1.0, 1.0);
            eff_gamma = pow(text_gamma, polarity);
        }
    }

    var bg_out = vec4<f32>(0.0);
    if gbg.a > 0.0 {
        bg_out = vec4<f32>(srgb_to_output(gbg.rgb), gbg.a);
    }

    let clip_box_id = u32(max(gclip.w, 0.0) + 0.5);

    var out: VsOut;
    out.clip = clip;
    out.color_alpha = vec4<f32>(fg_out, group_alpha);
    out.glyph_uv = uv;
    out.world = world;
    out.glyph_meta = vec4<u32>(band_start_for_fragment, curve_count, mode, extra);
    out.emoji_uv = emoji_uv;
    out.emoji_layer_clip = vec2<u32>(emoji_layer, clip_box_id);
    out.group_rgb_gamma = vec4<f32>(group_rgb_out, eff_gamma);
    out.bg_color = bg_out;
    out.ink_scale_em = ink_scale_em;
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

// Analytic quadratic Bezier coverage along the +X ray for two adjacent sub-boxes
// `[-sub_w, 0]` (left/bottom) and `[0, +sub_w]` (right/top) around `mid`, taking
// hoisted X coefficients `(ax, bx, cx)` and ray-shifted Y coordinates `(p0y, p1y, p2y)`
// (preserving Lengyel's pre-shift cancellation avoidance).
fn eval_coverage_pair_y(
    inv_sub_w: f32,
    dilate: f32,
    ax: f32,
    bx: f32,
    cx: f32,
    p0y: f32,
    p1y: f32,
    p2y: f32,
) -> vec4<f32> {
    let ay = p0y - 2.0 * p1y + p2y;
    let by = p0y - p1y;

    var t0 = -1.0;
    var t1 = -1.0;
    var solvable = true;

    if abs(ay) >= 1e-5 {
        let radicand = by * by - ay * p0y;
        if radicand > 0.0 {
            let s = sqrt(radicand);
            let q = by + select(-s, s, by >= 0.0);
            if by >= 0.0 {
                t0 = p0y / q;
                t1 = q / ay;
            } else {
                t0 = q / ay;
                t1 = p0y / q;
            }
        } else {
            solvable = false;
        }
    } else {
        let denom = p0y - p2y;
        if abs(denom) >= 1e-6 {
            let t = p0y / denom;
            if p0y < p2y {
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
            let x = (ax * t0 - 2.0 * bx) * t0 + cx;
            let s = x * inv_sub_w;
            let ua = clamp(s + 1.0 + dilate, 0.0, 1.0);
            let ub = clamp(s + dilate, 0.0, 1.0);
            cov_a += ua;
            cov_b += ub;
            wgt_a = max(wgt_a, 1.0 - abs(2.0 * ua - 1.0));
            wgt_b = max(wgt_b, 1.0 - abs(2.0 * ub - 1.0));
        }
        if t1 >= 0.0 && t1 < 1.0 {
            let x = (ax * t1 - 2.0 * bx) * t1 + cx;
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

// Single-ray wrapper around `eval_coverage_pair_y` for split-band loops (`hb0 != hb1`, `vb0 != vb1`).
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

    let ax = p0.x - 2.0 * p1.x + p2.x;
    let bx = p0.x - p1.x;
    return eval_coverage_pair_y(inv_sub_w, dilate, ax, bx, p0.x, p0.y, p1.y, p2.y);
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
            rgb = s.rgb * in.group_rgb_gamma.rgb * alpha;
        } else {
            rgb = linear_to_srgb(s.rgb) * in.group_rgb_gamma.rgb * alpha;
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
    let is_ink = mode == MODE_INK;
    // Uniform em-space pixel footprint so Greeking and minification behave identically
    // across narrow glyphs (`.`) and wide glyphs (`W`). Skipped on MODE_OUTLINE/MODE_SPRITE.
    var footprint_em = fw;
    if is_ink {
        footprint_em = fw * in.ink_scale_em;
    }
    let em_px = 1.0 / max(footprint_em.y, 1e-4);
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
            let fw_max = max(footprint_em.x, footprint_em.y);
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
        let bbox_packed = select(extra, 0xFFFF0000u, is_sprite || is_ink || extra == 0u);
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
                let min_x_h = -(sub_w.x * (1.0 + dilate));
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
                    let p0x = q0.x - mid.x;
                    let p1x = q1.x - mid.x;
                    let p2x = q2.x - mid.x;
                    if p0x <= min_x_h && p1x <= min_x_h && p2x <= min_x_h {
                        continue;
                    }
                    let p0y0 = q0.y - y0;
                    let p1y0 = q1.y - y0;
                    let p2y0 = q2.y - y0;
                    let hit0 = !((p0y0 > 0.0 && p1y0 > 0.0 && p2y0 > 0.0) || (p0y0 < 0.0 && p1y0 < 0.0 && p2y0 < 0.0));
                    let p0y1 = q0.y - y1;
                    let p1y1 = q1.y - y1;
                    let p2y1 = q2.y - y1;
                    let hit1 = !((p0y1 > 0.0 && p1y1 > 0.0 && p2y1 > 0.0) || (p0y1 < 0.0 && p1y1 < 0.0 && p2y1 < 0.0));
                    if !hit0 && !hit1 {
                        continue;
                    }
                    let ax = p0x - 2.0 * p1x + p2x;
                    let bx = p0x - p1x;
                    if hit0 {
                        let r0 = eval_coverage_pair_y(
                            inv_sub_w.x,
                            dilate,
                            ax,
                            bx,
                            p0x,
                            p0y0,
                            p1y0,
                            p2y0,
                        );
                        xc_bl += r0.x;
                        xc_br += r0.y;
                        xw_bl = max(xw_bl, r0.z);
                        xw_br = max(xw_br, r0.w);
                    }
                    if hit1 {
                        let r1 = eval_coverage_pair_y(
                            inv_sub_w.x,
                            dilate,
                            ax,
                            bx,
                            p0x,
                            p0y1,
                            p1y1,
                            p2y1,
                        );
                        xc_tl += r1.x;
                        xc_tr += r1.y;
                        xw_tl = max(xw_tl, r1.z);
                        xw_tr = max(xw_tr, r1.w);
                    }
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
                let min_x_v = -(sub_w.y * (1.0 + dilate));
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
                    let p0x = q0.y - mid.y;
                    let p1x = q1.y - mid.y;
                    let p2x = q2.y - mid.y;
                    if p0x <= min_x_v && p1x <= min_x_v && p2x <= min_x_v {
                        continue;
                    }
                    let p0y0 = x0 - q0.x;
                    let p1y0 = x0 - q1.x;
                    let p2y0 = x0 - q2.x;
                    let hit0 = !((p0y0 > 0.0 && p1y0 > 0.0 && p2y0 > 0.0) || (p0y0 < 0.0 && p1y0 < 0.0 && p2y0 < 0.0));
                    let p0y1 = x1 - q0.x;
                    let p1y1 = x1 - q1.x;
                    let p2y1 = x1 - q2.x;
                    let hit1 = !((p0y1 > 0.0 && p1y1 > 0.0 && p2y1 > 0.0) || (p0y1 < 0.0 && p1y1 < 0.0 && p2y1 < 0.0));
                    if !hit0 && !hit1 {
                        continue;
                    }
                    let ax = p0x - 2.0 * p1x + p2x;
                    let bx = p0x - p1x;
                    if hit0 {
                        let r0 = eval_coverage_pair_y(
                            inv_sub_w.y,
                            dilate,
                            ax,
                            bx,
                            p0x,
                            p0y0,
                            p1y0,
                            p2y0,
                        );
                        yc_bl += r0.x;
                        yc_tl += r0.y;
                        yw_bl = max(yw_bl, r0.z);
                        yw_tl = max(yw_tl, r0.w);
                    }
                    if hit1 {
                        let r1 = eval_coverage_pair_y(
                            inv_sub_w.y,
                            dilate,
                            ax,
                            bx,
                            p0x,
                            p0y1,
                            p1y1,
                            p2y1,
                        );
                        yc_br += r1.x;
                        yc_tr += r1.y;
                        yw_br = max(yw_br, r1.z);
                        yw_tr = max(yw_tr, r1.w);
                    }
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
        let greek_min_y = select(0.20, 0.0, is_ink);
        let greek_max_y = select(0.75, 1.0, is_ink);
        let dy = max(fw.y, 1e-4);
        let y_cov = clamp((in.glyph_uv.y - greek_min_y) / dy + 0.5, 0.0, 1.0)
                  - clamp((in.glyph_uv.y - greek_max_y) / dy + 0.5, 0.0, 1.0);
        let dx = max(fw.x, 1e-4);
        let x_cov = clamp((in.glyph_uv.x - 0.0) / dx + 0.5, 0.0, 1.0)
                  - clamp((in.glyph_uv.x - 1.0) / dx + 0.5, 0.0, 1.0);
        let bar_cov = clamp(x_cov * y_cov, 0.0, 1.0);
        cov = mix(cov, bar_cov, greek);
    }

    if (params.flags & FIELD_FLAG_TARGET_SRGB) != 0u {
        let eff_gamma = in.group_rgb_gamma.w;
        if cov > 0.0 && cov < 1.0 && abs(eff_gamma - 1.0) > 1e-4 {
            cov = pow(cov, eff_gamma);
        }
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
    let bg_rgb = in.bg_color.rgb * bg_alpha;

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
