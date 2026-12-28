// stage_unfocused_fx.wgsl — Dual-Kawase blur + Rec.709 desaturate + dim post-pass for
// unfocused tiled panes in `glyph-compose`.
//
// Entry points:
//   - `vs_fullscreen`: 3-vertex fullscreen triangle (`0..3`), UV top-left `(0, 0)` to bottom-right `(1, 1)`.
//   - `fs_kawase_down`: 5-tap Dual-Kawase downsample (center*4 + 4 diagonal corners / 8).
//   - `fs_kawase_up`: 8-tap Dual-Kawase upsample (4 cardinal*1 + 4 diagonal*2 / 12).
//   - `fs_composite`: optional final 8-tap Dual-Kawase upsample + smooth sub-radius blend with
//     sharp `scene_tex`, followed by Rec.709 desaturation and dimming (handling sRGB vs non-sRGB
//     targets cleanly).

const FX_FLAG_TARGET_SRGB: u32 = 1u;
const FX_FLAG_PRESERVE_BG: u32 = 2u;

struct FxParams {
    // xy: texel offset delta in UV space for Kawase taps.
    // z: smooth blend factor in [0, 1] between sharp `scene_tex` (0) and Kawase `blur_tex` (1).
    // w: Rec.709 desaturation strength in [0, 1].
    blur_and_desat: vec4<f32>,
    // x: dimming strength in [0, 1] (`rgb *= 1.0 - dim`).
    // y: bitflags (`FX_FLAG_TARGET_SRGB`, `FX_FLAG_PRESERVE_BG`) as f32.
    // zw: reserved.
    dim_and_flags: vec4<f32>,
};

@group(0) @binding(0) var scene_tex: texture_2d<f32>;
@group(0) @binding(1) var blur_tex: texture_2d<f32>;
@group(0) @binding(2) var linear_samp: sampler;
@group(1) @binding(0) var<uniform> params: FxParams;

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_fullscreen(@builtin(vertex_index) vi: u32) -> VsOut {
    let x = f32((vi & 1u) << 2u) - 1.0;
    let y = f32((vi & 2u) << 1u) - 1.0;
    var out: VsOut;
    out.clip_pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>(0.5 * (x + 1.0), 0.5 * (1.0 - y));
    return out;
}

fn kawase_upsample(uv: vec2<f32>, d: vec2<f32>) -> vec4<f32> {
    var sum = textureSample(blur_tex, linear_samp, uv + vec2<f32>(-d.x * 2.0, 0.0));
    sum += textureSample(blur_tex, linear_samp, uv + vec2<f32>(-d.x, d.y)) * 2.0;
    sum += textureSample(blur_tex, linear_samp, uv + vec2<f32>(0.0, d.y * 2.0));
    sum += textureSample(blur_tex, linear_samp, uv + vec2<f32>(d.x, d.y)) * 2.0;
    sum += textureSample(blur_tex, linear_samp, uv + vec2<f32>(d.x * 2.0, 0.0));
    sum += textureSample(blur_tex, linear_samp, uv + vec2<f32>(d.x, -d.y)) * 2.0;
    sum += textureSample(blur_tex, linear_samp, uv + vec2<f32>(0.0, -d.y * 2.0));
    sum += textureSample(blur_tex, linear_samp, uv + vec2<f32>(-d.x, -d.y)) * 2.0;
    return sum * (1.0 / 12.0);
}

fn srgb_to_linear_ch(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn linear_to_srgb_ch(c: f32) -> f32 {
    let v = max(c, 0.0);
    if v <= 0.0031308 {
        return v * 12.92;
    }
    return 1.055 * pow(v, 1.0 / 2.4) - 0.055;
}

@fragment
fn fs_kawase_down(in: VsOut) -> @location(0) vec4<f32> {
    let d = params.blur_and_desat.xy;
    var sum = textureSample(blur_tex, linear_samp, in.uv) * 4.0;
    sum += textureSample(blur_tex, linear_samp, in.uv + vec2<f32>(-d.x, -d.y));
    sum += textureSample(blur_tex, linear_samp, in.uv + vec2<f32>(d.x, -d.y));
    sum += textureSample(blur_tex, linear_samp, in.uv + vec2<f32>(-d.x, d.y));
    sum += textureSample(blur_tex, linear_samp, in.uv + vec2<f32>(d.x, d.y));
    return sum * 0.125;
}

@fragment
fn fs_kawase_up(in: VsOut) -> @location(0) vec4<f32> {
    return kawase_upsample(in.uv, params.blur_and_desat.xy);
}

@fragment
fn fs_composite(in: VsOut) -> @location(0) vec4<f32> {
    let blur_mix = clamp(params.blur_and_desat.z, 0.0, 1.0);
    let desat = clamp(params.blur_and_desat.w, 0.0, 1.0);
    let dim = clamp(params.dim_and_flags.x, 0.0, 1.0);
    let flags = u32(params.dim_and_flags.y);
    let target_srgb = (flags & FX_FLAG_TARGET_SRGB) != 0u;
    let preserve_bg = (flags & FX_FLAG_PRESERVE_BG) != 0u;

    var c: vec4<f32>;
    if blur_mix <= 0.0001 {
        c = textureSample(scene_tex, linear_samp, in.uv);
    } else if blur_mix >= 0.9999 {
        c = kawase_upsample(in.uv, params.blur_and_desat.xy);
    } else {
        let sharp = textureSample(scene_tex, linear_samp, in.uv);
        let blurred = kawase_upsample(in.uv, params.blur_and_desat.xy);
        c = mix(sharp, blurred, blur_mix);
    }

    var rgb = c.rgb;
    if desat > 0.0001 {
        if target_srgb {
            // Hardware `textureSample` decoded sRGB -> linear; Rec.709 luma commutes directly
            // with premultiplied alpha in linear light.
            let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
            rgb = mix(rgb, vec3<f32>(luma), desat);
        } else if c.a > 1e-4 {
            let unpre = clamp(rgb / c.a, vec3<f32>(0.0), vec3<f32>(1.0));
            let lin = vec3<f32>(
                srgb_to_linear_ch(unpre.x),
                srgb_to_linear_ch(unpre.y),
                srgb_to_linear_ch(unpre.z),
            );
            let luma = dot(lin, vec3<f32>(0.2126, 0.7152, 0.0722));
            let desat_lin = mix(lin, vec3<f32>(luma), desat);
            let enc = vec3<f32>(
                linear_to_srgb_ch(desat_lin.x),
                linear_to_srgb_ch(desat_lin.y),
                linear_to_srgb_ch(desat_lin.z),
            );
            rgb = enc * c.a;
        }
    }

    rgb = rgb * (1.0 - dim);

    if preserve_bg {
        return vec4<f32>(rgb, c.a);
    }
    return vec4<f32>(rgb, 1.0);
}
