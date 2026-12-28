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
//   - Hazard mode (`style.w == 2`): opt-in permanent-kill confirmation overlay with diagonal
//     45-degree amber/dark caution stripes on the rounded border (`style.x` width), a subtle
//     translucent caution wash over the interior, and top/bottom depleting countdown bars driven
//     by `draw.aux = [progress, stripe_period_px, bar_height_px, wash_alpha]` and `draw.color`.
//   - Outset frame mode (`style.w == 3`): non-overlapping window focus/border indicator drawn
//     strictly outside `rect` (`d > 0` of the slab SDF): a crisp hairline of width `style.x`
//     in `border`, plus an optional soft quadratic outer halo of width `draw.aux.x` in `fill`.
//     Interior pixels (`d <= -0.5 * aa`) discard so window content is never overlapped.
//   - Hard rect mode (`style.w == 4`): zero-fringe solid fill (skips `AA_MARGIN` and
//     `sd_round_box`) for terminal panels, per-cell/selection backgrounds, cursors, and
//     underline/strikethrough rules so adjacent translucent cells tile with a 0-px seam.
//   - Shadow mode (`style.w == 5`): a soft drop shadow under a floating card. The quad grows by
//     the blur (`style.x`); coverage is full a quarter blur inside the rounded box and falls
//     off cubically to nothing `style.x` px outside it, in `fill` (no border).
//   - Comet mode (`style.w == 6`): world-space tapered cursor comet trail (`CursorTrailDraw`)
//     drawn above panes without clipping. `draw.rect` carries the head cursor rect `[0,0,hw,hh]`,
//     `draw.aux = [tail_x, tail_y, tail_scale, glow_px]`, and `in.p` is surface-local px directly.
//   - Empty-glow mode (`style.w == 7`): border-only luminous empty-slot perimeter glow with a
//     smooth top-to-bottom vertical gradient, crisp centered hairline (`style.x`), bidirectional
//     quadratic border glow (`draw.aux = [outer_glow_px, inner_glow_px, bottom_grad_min, top_grad_boost]`),
//     and 0 interior fill (interior pixels discard so pure canvas shows through).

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
    // x: border width (shadow: blur), y: corner radius, z: local z bias (larger = nearer), w: mode (0 rect, 1 grid, 2 hazard, 3 outset frame, 4 hard rect, 5 shadow, 6 comet, 7 empty glow).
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
const MODE_HAZARD: f32 = 2.0;
const MODE_OUTSET_FRAME: f32 = 3.0;
const MODE_HARD_RECT: f32 = 4.0;
const MODE_SHADOW: f32 = 5.0;
const MODE_COMET: f32 = 6.0;
const MODE_EMPTY_GLOW: f32 = 7.0;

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
    let is_hard = inst.style.w == MODE_HARD_RECT;
    let is_grid = inst.style.w == MODE_GRID;
    let is_outset = inst.style.w == MODE_OUTSET_FRAME;
    let is_shadow = inst.style.w == MODE_SHADOW;
    let is_comet = inst.style.w == MODE_COMET;
    let is_empty_glow = inst.style.w == MODE_EMPTY_GLOW;
    let use_outset_strip = is_outset && draw.rect.z > 0.0 && draw.rect.w > 0.0;

    let inst_half = 0.5 * max(inst.rect.zw, vec2<f32>(0.0));
    let inst_center = inst.rect.xy + inst_half;
    let glow_w = select(0.0, max(draw.aux.x, 0.0), is_outset);
    let base_margin = select(AA_MARGIN, 0.0, is_hard || is_grid || use_outset_strip || is_comet);
    var margin = select(
        base_margin,
        max(inst.style.x, 0.0) + glow_w + AA_MARGIN + 1.0,
        is_outset && !use_outset_strip,
    );
    if is_shadow {
        // The shadow fades out `blur` px past the box: the quad reaches that far.
        margin = max(inst.style.x, 0.0) + AA_MARGIN;
    } else if is_empty_glow {
        margin = max(draw.aux.x, 0.0) + max(inst.style.x, 0.0) + AA_MARGIN + 1.0;
    }
    let local_xy = inst_center + (corner * 2.0 - 1.0) * (inst_half + vec2<f32>(margin));
    let half = select(inst_half, 0.5 * max(draw.rect.zw, vec2<f32>(0.0)), use_outset_strip);
    let sdf_center = select(inst_center, draw.rect.xy + half, use_outset_strip);
    let p = select(local_xy - sdf_center, local_xy, is_comet);
    let local = vec4<f32>(local_xy, draw.params.y + inst.style.z, 1.0);
    let world = draw.model * local;

    let r = clamp(inst.style.y, 0.0, min(half.x, half.y));
    var out: VsOut;
    out.clip_pos = draw.view_proj * world;
    out.p = p;
    out.world = world.xyz / world.w;
    out.half_size = half;
    if inst.style.w == MODE_HAZARD {
        // Hazard mode mixes raw sRGB channels with dynamic alphas before calling `premul_out`.
        out.fill = inst.fill;
        out.border = inst.border;
    } else {
        out.fill = premul_out(inst.fill);
        out.border = premul_out(inst.border);
    }
    out.radii = r * vec4<f32>(
        corner_on(inst.corners, 8u),
        corner_on(inst.corners, 4u),
        corner_on(inst.corners, 2u),
        corner_on(inst.corners, 1u),
    );
    out.border_width = max(inst.style.x, 0.0);
    out.grid = vec4<f32>(max(inst.style.x, 0.0), max(inst.style.y, 1.0), 0.0, inst.style.w);
    if is_grid || is_hard || is_comet {
        out.radii = vec4<f32>(0.0);
    }
    if is_hard && (inst.rect.z <= 0.0 || inst.rect.w <= 0.0 || inst.fill.a <= 0.0) {
        out.clip_pos = vec4<f32>(2.0, 2.0, 2.0, 1.0);
    }
    return out;
}

// Signed distance to a rounded box of half-size `half` with radius `r` (negative inside).
fn sd_round_box(p: vec2<f32>, half: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// Exact 2D analytic SDF for an uneven capsule from `pa` (radius `r1`) to `pb` (radius `r2`).
// Handles short segments where one endpoint circle encloses the other without NaN.
fn sd_uneven_capsule(p: vec2<f32>, pa: vec2<f32>, pb: vec2<f32>, r1: f32, r2: f32) -> f32 {
    let ba = pb - pa;
    let h = length(ba);
    if h <= 1e-4 {
        return length(p - pa) - max(r1, r2);
    }
    let dir = ba / h;
    let perp = vec2<f32>(-dir.y, dir.x);
    let rel = p - pa;
    let q = vec2<f32>(abs(dot(rel, perp)), dot(rel, dir));
    let b = (r1 - r2) / h;
    if b >= 1.0 {
        return length(q) - r1;
    }
    if b <= -1.0 {
        return length(q - vec2<f32>(0.0, h)) - r2;
    }
    let a = sqrt(max(1.0 - b * b, 0.0));
    let k = dot(q, vec2<f32>(-b, a));
    if k < 0.0 {
        return length(q) - r1;
    }
    if k > a * h {
        return length(q - vec2<f32>(0.0, h)) - r2;
    }
    return dot(q, vec2<f32>(a, b)) - r1;
}

@fragment
fn fs_shape(in: VsOut) -> @location(0) vec4<f32> {
    // Derivatives first, in uniform control flow (`dpx`/`dpy` also derive `diag_fw` with no 3rd op).
    let dpx = dpdx(in.p);
    let dpy = dpdy(in.p);

    if (u32(draw.params.z) & FLAG_CLIP) != 0u {
        let u = (draw.clip_box * vec4<f32>(in.world, 1.0)).xyz;
        if any(abs(u) > vec3<f32>(1.0)) {
            discard;
        }
    }

    if in.grid.w == MODE_HARD_RECT {
        let c = in.fill * clamp(draw.params.x, 0.0, 1.0);
        if c.a <= 1.0 / 1024.0 {
            discard;
        }
        if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        return c;
    }

    let fw = abs(dpx) + abs(dpy);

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
        let c = in.fill * line * fade * edge * clamp(draw.params.x, 0.0, 1.0);
        if c.a <= 1.0 / 1024.0 {
            discard;
        }
        if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        return c;
    }

    let aa = max(0.5 * (fw.x + fw.y), 1e-4);

    if in.grid.w == MODE_HAZARD {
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
        if outer <= 1.0 / 1024.0 {
            discard;
        }

        let diag = (in.p.x + in.p.y) * 0.70710678;
        let diag_fw = max((abs(dpx.x + dpx.y) + abs(dpy.x + dpy.y)) * 0.70710678, 1e-4);

        let progress = clamp(draw.aux.x, 0.0, 1.0);
        let period = max(draw.aux.y, 4.0);
        let bar_h = max(draw.aux.z, 0.0);
        let wash_alpha = clamp(draw.aux.w, 0.0, 0.5);

        // Smooth march and gentle urgency pulse driven deterministically by `progress` (1 -> 0).
        let elapsed = 1.0 - progress;
        let scroll = elapsed * period * 3.0;
        let pulse = 0.84 + 0.16 * sin(elapsed * 18.849556);

        // 45-degree diagonal caution stripe mask (1 = amber stripe, 0 = dark stripe),
        // analytically anti-aliased in slab-local coordinates and faded against moire at distance.
        let phase = fract((diag - scroll) / period);
        let tri = abs(phase - 0.5);
        let stripe_dist = (tri - 0.25) * period;
        let stripe_raw = clamp(0.5 + stripe_dist / diag_fw, 0.0, 1.0);
        let moire = 1.0 - smoothstep(0.25 * period, 0.55 * period, diag_fw);
        let stripe = mix(0.5, stripe_raw, moire);

        // Bold outer caution-stripe border frame around the rounded slab.
        let bw = in.border_width;
        let border_mask = clamp(0.5 + (d + bw) / aa, 0.0, 1.0);

        // Crisp 1.5 px warning accent hairline separating the hazard border from content.
        let inner_d = abs(d + bw);
        let hairline_mask = clamp(0.5 + (0.75 - inner_d) / aa, 0.0, 1.0);

        // Subtle diagonal caution wash + soft perimeter danger glow across the content interior
        // so the window is unmistakably armed while terminal/app text stays crisp and readable.
        let glow_depth = max(bw * 2.4, 24.0);
        let edge_glow = clamp(1.0 + (d + bw) / glow_depth, 0.0, 1.0);
        let edge_glow_sq = edge_glow * edge_glow;
        let interior_amber = vec4<f32>(in.fill.rgb, (wash_alpha + 0.14 * edge_glow_sq) * pulse);
        let interior_dark = vec4<f32>(in.border.rgb, 0.06 + 0.10 * edge_glow_sq);
        let premul_interior = mix(premul_out(interior_dark), premul_out(interior_amber), stripe);

        // High-contrast diagonal caution stripes on the outer border frame (opaque so any
        // focus/urgent border underneath never bleeds a coloured halo around the perimeter).
        let frame_amber = vec4<f32>(in.fill.rgb * (0.88 + 0.12 * pulse), in.fill.a);
        let premul_frame = mix(premul_out(in.border), premul_out(frame_amber), stripe);

        // Combine interior wash, bold hazard border frame, and crisp inner hairline in premul space.
        var col = mix(premul_interior, premul_frame, border_mask);
        let accent = draw.color;
        col = mix(col, premul_out(accent), hairline_mask * 0.92);

        // Crisp 3-second depleting countdown progress bar along top & bottom inner edges
        // (just inside the hazard border frame, shrinking left-to-right as progress -> 0).
        if bar_h > 0.0 {
            let local_pos = in.p + in.half_size;
            let slab_size = 2.0 * in.half_size;
            let fwx = max(fw.x, 1e-4);
            let fwy = max(fw.y, 1e-4);
            let inner_w = max(slab_size.x - 2.0 * bw, 1.0);
            let inner_x = local_pos.x - bw;
            let in_x = clamp(0.5 + min(inner_x, inner_w - inner_x) / fwx, 0.0, 1.0);

            let top_y_dist = max(bw - local_pos.y, local_pos.y - (bw + bar_h));
            let top_bar = clamp(0.5 - top_y_dist / fwy, 0.0, 1.0);

            let bot_top = slab_size.y - bw - bar_h;
            let bot_bot = slab_size.y - bw;
            let bot_y_dist = max(bot_top - local_pos.y, local_pos.y - bot_bot);
            let bot_bar = clamp(0.5 - bot_y_dist / fwy, 0.0, 1.0);

            let fits = select(0.0, 1.0, slab_size.y > 2.0 * (bw + bar_h) + 8.0 && slab_size.x > 2.0 * bw + 8.0);
            let bar_mask = max(top_bar, bot_bar) * in_x * (1.0 - border_mask) * fits;
            if bar_mask > 1.0 / 1024.0 {
                let fill_edge = progress * inner_w;
                let filled = clamp(0.5 + (fill_edge - inner_x) / fwx, 0.0, 1.0);
                let track_col = vec4<f32>(0.08, 0.03, 0.03, 0.90);
                let bar_fill = vec4<f32>(mix(accent.rgb, in.fill.rgb, 0.30 * pulse), 0.98);
                let premul_bar = mix(premul_out(track_col), premul_out(bar_fill), filled);
                col = mix(col, premul_bar, bar_mask);
            }
        }

        let c = col * outer * clamp(draw.params.x, 0.0, 1.0);
        if c.a <= 1.0 / 1024.0 {
            discard;
        }
        if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        return c;
    }

    if in.grid.w == MODE_OUTSET_FRAME {
        // +Y is down: p.y < 0 is the top edge.
        var r = in.radii.w;
        if in.p.x < 0.0 && in.p.y < 0.0 {
            r = in.radii.x;
        } else if in.p.x >= 0.0 && in.p.y < 0.0 {
            r = in.radii.y;
        } else if in.p.x >= 0.0 && in.p.y >= 0.0 {
            r = in.radii.z;
        }

        // Exact signed distance to the slab rect: d <= 0 is content interior, d > 0 is outset.
        let d = sd_round_box(in.p, in.half_size, r);
        let bw = in.border_width;
        let glow_w = max(draw.aux.x, 0.0);

        // Box-filter coverage of [0, bw] outside the slab: 0.0 on interior pixels (d <= -0.5 * aa),
        // crisp hairline strictly outside the slab boundary.
        let outside = clamp(0.5 + d / aa, 0.0, 1.0);
        var hairline = 0.0;
        if bw > 0.0 && in.border.a > 0.0 {
            hairline = outside - clamp(0.5 + (d - bw) / aa, 0.0, 1.0);
        }
        var col = in.border * hairline;

        // Soft quadratic outer halo strictly outside the slab when enabled (focused/urgent).
        if glow_w > 0.0 && in.fill.a > 0.0 && outside > 0.0 {
            let t = clamp((d - bw) / glow_w, 0.0, 1.0);
            let falloff = (1.0 - t) * (1.0 - t);
            let halo = in.fill * (falloff * outside);
            col = col + halo * (1.0 - col.a);
        }

        let c = col * clamp(draw.params.x, 0.0, 1.0);
        if c.a <= 1.0 / 1024.0 {
            discard;
        }
        if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        return c;
    }

    if in.grid.w == MODE_SHADOW {
        // +Y is down: p.y < 0 is the top edge.
        var r = in.radii.w;
        if in.p.x < 0.0 && in.p.y < 0.0 {
            r = in.radii.x;
        } else if in.p.x >= 0.0 && in.p.y < 0.0 {
            r = in.radii.y;
        } else if in.p.x >= 0.0 && in.p.y >= 0.0 {
            r = in.radii.z;
        }
        // Full a quarter blur inside the box, nothing `blur` px outside it, a cubic between:
        // a soft penumbra with no visible edge at either end.
        let d = sd_round_box(in.p, in.half_size, r);
        let blur = max(in.border_width, 1.0);
        let t = clamp((d + 0.25 * blur) / (1.25 * blur), 0.0, 1.0);
        let falloff = (1.0 - t) * (1.0 - t) * (1.0 - t);
        let c = in.fill * falloff * clamp(draw.params.x, 0.0, 1.0);
        if c.a <= 1.0 / 1024.0 {
            discard;
        }
        if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        return c;
    }

    if in.grid.w == MODE_COMET {
        let head_half = 0.5 * max(draw.rect.zw, vec2<f32>(0.0));
        let head_c = draw.rect.xy + head_half;
        let tail_c = draw.aux.xy;
        let head_r = min(1.0, min(head_half.x, head_half.y));
        let d_head = sd_round_box(in.p - head_c, head_half, head_r);

        let v = tail_c - head_c;
        let len_v = length(v);
        var d = d_head;
        var tail_fade = 1.0;
        if len_v > 0.5 {
            let dir = v / len_v;
            let perp = vec2<f32>(-dir.y, dir.x);
            let r0 = abs(perp.x) * head_half.x + abs(perp.y) * head_half.y;
            let r1 = max(r0 * clamp(draw.aux.z, 0.02, 1.0), 0.75);
            let front_half = abs(dir.x) * head_half.x + abs(dir.y) * head_half.y;
            let d_capsule = sd_uneven_capsule(in.p, head_c, tail_c, r0, r1);
            let d_trail = max(d_capsule, -dot(in.p - head_c, dir) - front_half);
            d = min(d_head, d_trail);
            let t = clamp(dot(in.p - head_c, dir) / len_v, 0.0, 1.0);
            tail_fade = mix(1.0, 0.42, t * t);
        }

        let core = clamp(0.5 - d / aa, 0.0, 1.0);
        let glow_px = max(draw.aux.w, 0.0);
        var glow = 0.0;
        if glow_px > 0.0 {
            let gt = 1.0 - clamp(d / glow_px, 0.0, 1.0);
            glow = gt * gt * 0.28 * (1.0 - core);
        }
        let c = in.fill * (core + glow) * tail_fade * clamp(draw.params.x, 0.0, 1.0);
        if c.a <= 1.0 / 1024.0 {
            discard;
        }
        if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
            return OVERDRAW_HEAT;
        }
        return c;
    }

    if in.grid.w == MODE_EMPTY_GLOW {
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
        let bw = in.border_width;
        let outer_glow = max(draw.aux.x, 0.0);
        let inner_glow = max(draw.aux.y, 0.0);

        var hairline = 0.0;
        if bw > 0.0 && in.border.a > 0.0 {
            hairline = clamp(0.5 + (0.5 * bw - abs(d)) / aa, 0.0, 1.0);
        }

        var glow = 0.0;
        if in.fill.a > 0.0 {
            if d > 0.0 {
                if outer_glow > 0.0 {
                    let t = clamp(d / outer_glow, 0.0, 1.0);
                    glow = (1.0 - t) * (1.0 - t);
                }
            } else if inner_glow > 0.0 {
                let t = clamp(-d / inner_glow, 0.0, 1.0);
                glow = (1.0 - t) * (1.0 - t);
            } else if d == 0.0 && outer_glow > 0.0 {
                glow = 1.0;
            }
        }

        let v_norm = clamp(
            (in.p.y + in.half_size.y) / max(2.0 * in.half_size.y, 1.0),
            0.0,
            1.0,
        );
        let base_grad = mix(1.0, clamp(draw.aux.z, 0.0, 1.0), smoothstep(0.0, 1.0, v_norm));
        let top_boost = max(draw.aux.w, 0.0) * (1.0 - smoothstep(0.0, 0.35, v_norm));
        let grad = base_grad + top_boost;

        let raw = (in.border * hairline + in.fill * glow) * grad * clamp(draw.params.x, 0.0, 1.0);
        let c = vec4<f32>(raw.rgb, min(raw.a, 1.0));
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
    let c = mix(in.fill, in.border, border_mix) * outer * clamp(draw.params.x, 0.0, 1.0);
    if c.a <= 1.0 / 1024.0 {
        discard;
    }
    if (u32(draw.params.z) & FLAG_DEBUG_OVERDRAW) != 0u {
        return OVERDRAW_HEAT;
    }
    return c;
}
