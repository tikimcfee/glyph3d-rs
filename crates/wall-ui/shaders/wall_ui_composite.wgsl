// Offscreen egui UI compositor for the terminal wall.
//
// `egui-wgpu` renders panels into an offscreen `Rgba8Unorm` texture using its
// preferred perceptual sRGB gamma shader (`fs_main_gamma_framebuffer`,
// premultiplied alpha). This shader composites ONLY the disjoint bounding
// quads of active UI panels onto the wall's swapchain (typically ~15% of
// screen tiles instead of 100%) and converts premultiplied sRGB to linear
// when targeting an sRGB framebuffer (`fs_main_srgb`).
//
// Per-quad `params` (`x = opacity`, `yzw` reserved) provides a clean GPU seam
// for future panel fade/slide/effect layers without re-running egui.

struct UiQuadIn {
    /// Destination rect in normalized [0..1] viewport coords (x0, y0, x1, y1, y-down).
    @location(0) dst_rect: vec4<f32>,
    /// Source UV rect in normalized [0..1] offscreen texture coords (u0, v0, u1, v1).
    @location(1) uv_rect: vec4<f32>,
    /// x = opacity multiplier (default 1.0); yzw reserved for future layer effects.
    @location(2) params: vec4<f32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) params: vec4<f32>,
};

@group(0) @binding(0) var ui_tex: texture_2d<f32>;
@group(0) @binding(1) var ui_sampler: sampler;

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, quad: UiQuadIn) -> VsOut {
    // Two-triangle quad: (0,0), (1,0), (0,1), (0,1), (1,0), (1,1).
    var corner: vec2<f32>;
    switch vid {
        case 0u: { corner = vec2<f32>(0.0, 0.0); }
        case 1u: { corner = vec2<f32>(1.0, 0.0); }
        case 2u: { corner = vec2<f32>(0.0, 1.0); }
        case 3u: { corner = vec2<f32>(0.0, 1.0); }
        case 4u: { corner = vec2<f32>(1.0, 0.0); }
        default: { corner = vec2<f32>(1.0, 1.0); }
    }

    let p = mix(quad.dst_rect.xy, quad.dst_rect.zw, corner);
    let ndc = vec2<f32>(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0);
    let uv = mix(quad.uv_rect.xy, quad.uv_rect.zw, corner);

    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = uv;
    out.params = quad.params;
    return out;
}

/// Exact IEC 61966-2-1 sRGB EOTF (component-wise).
fn srgb_to_linear_channel(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_channel(rgb.r),
        srgb_to_linear_channel(rgb.g),
        srgb_to_linear_channel(rgb.b),
    );
}

/// Target is an sRGB framebuffer (`Bgra8UnormSrgb` / `Rgba8UnormSrgb`):
/// decode premultiplied sRGB from the offscreen `Rgba8Unorm` layer to
/// premultiplied linear for hardware sRGB encode on store.
@fragment
fn fs_main_srgb(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSampleLevel(ui_tex, ui_sampler, in.uv, 0.0);
    let opacity = clamp(in.params.x, 0.0, 1.0);
    let a = c.a * opacity;
    if a <= 0.0001 {
        discard;
    }
    let rgb_srgb = clamp(c.rgb / max(c.a, 1e-5), vec3<f32>(0.0), vec3<f32>(1.0));
    let rgb_lin = srgb_to_linear(rgb_srgb);
    return vec4<f32>(rgb_lin * a, a);
}

/// Target is a non-sRGB gamma framebuffer (`Rgba8Unorm` / `Bgra8Unorm`):
/// offscreen pixels are already premultiplied sRGB.
@fragment
fn fs_main_gamma(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSampleLevel(ui_tex, ui_sampler, in.uv, 0.0);
    let opacity = clamp(in.params.x, 0.0, 1.0);
    let a = c.a * opacity;
    if a <= 0.0001 {
        discard;
    }
    return c * opacity;
}
