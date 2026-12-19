//! Where the glyph shaders' antialiasing footprint comes from (C35, 2026-10-24).
//!
//! Coverage, dilation and Greeking read `fw`: how much of the glyph's `[0,1]²`
//! cell one screen pixel spans (`dpdx`/`dpdy` isotropic Euclidean norm in the
//! hardware form). On Apple's TBDR GPUs, hardware derivatives across 2×2 quad
//! lanes can vary with GPU timing when a hidden quad-mate lane is depth-rejected
//! before vs after shading (`out/APPLE-TBDR-FOOTPRINT-2026-10-24.md`).
//!
//! [`Footprint::Analytic`] removes the 2×2 quad from the arithmetic. The vertex
//! stage already knows the glyph quad's projective map `clip(u, v) = C0 + u·Cu + v·Cv`
//! over the uncropped `[0, 1]²` glyph UV space (even when the quad itself is
//! cropped to a tight outline bounding box: `C0 = foot_clip - uv.x·Cu - uv.y·Cv`).
//! It hands the fragment stage those three vectors in pixel units as flat varyings.
//! The fragment rebuilds its own `clip` from `in.glyph_uv` and inverts the 2×2
//! Jacobian of pixel position with respect to `(u, v)`, giving both the exact
//! isotropic Euclidean `fw` and exact `textureSampleGrad` gradients for color emoji.
//!
//! Hardware stays the default. The analytic form is derived from the canonical
//! shader source by anchored substitution so there is ONE coverage body and two
//! derivative sources. Every anchor must match exactly once, or this panics.

/// The source of the glyph shaders' AA footprint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Footprint {
    /// Hardware `dpdx`/`dpdy` isotropic Euclidean norm and implicit-gradient
    /// `textureSample`: the shader source as written.
    #[default]
    Hardware,
    /// Analytic Jacobian of the quad's projective map, from flat varyings.
    Analytic,
}

struct Edit {
    what: &'static str,
    from: &'static str,
    to: &'static str,
}

/// Derive the Apple TBDR analytic-footprint form of the unified glyph shader.
///
/// The unified shader computes dynamic `quad_w`, `quad_h`, and cropped `uv`
/// inside `vs_glyph_core`, so no per-mode `quad_height` expression is needed.
pub fn analytic_source(src: &str) -> String {
    let edits = [
        Edit {
            what: "three flat varyings for the quad's projective map in pixel units",
            from: "    @location(7) @interpolate(flat) bg_color: vec4<f32>,\n};",
            to: "    @location(7) @interpolate(flat) bg_color: vec4<f32>,\n    @location(8) @interpolate(flat) foot_p0: vec3<f32>,\n    @location(9) @interpolate(flat) foot_pu: vec3<f32>,\n    @location(10) @interpolate(flat) foot_pv: vec3<f32>,\n};",
        },
        Edit {
            what: "the corner's clip position, kept before vertex culls overwrite it",
            from: "    var clip = camera.view_proj * vec4<f32>(world, 1.0);\n",
            to: "    var clip = camera.view_proj * vec4<f32>(world, 1.0);\n    let foot_clip = clip;\n",
        },
        Edit {
            what: "the vertex stage writes the projective map over uncropped glyph UV",
            from: "    out.bg_color = gbg;\n    return out;\n}",
            to: "    out.bg_color = gbg;\n    // Analytic footprint (glyph-field footprint.rs): d(world)/du and d(world)/dv are\n    // the uncropped glyph cell's edges through group scale and rotation; C0 is exact\n    // even when VS crops the quad to a tight outline bounding box.\n    let foot_eu = vec3<f32>(quad_w, 0.0, 0.0) * gscale.xyz;\n    let foot_ev = vec3<f32>(0.0, quad_h, 0.0) * gscale.xyz;\n    let foot_qu = cross(gquat.xyz, foot_eu) + foot_eu * gquat.w;\n    let foot_qv = cross(gquat.xyz, foot_ev) + foot_ev * gquat.w;\n    let foot_cu = camera.view_proj * vec4<f32>(foot_eu + 2.0 * cross(gquat.xyz, foot_qu), 0.0);\n    let foot_cv = camera.view_proj * vec4<f32>(foot_ev + 2.0 * cross(gquat.xyz, foot_qv), 0.0);\n    let foot_c0 = foot_clip - uv.x * foot_cu - uv.y * foot_cv;\n    // NDC to pixels: x' = x * w/2, y' = -y * h/2 (offsets drop out of a derivative).\n    let foot_s = vec3<f32>(camera.viewport.x * 0.5, -camera.viewport.y * 0.5, 1.0);\n    out.foot_p0 = foot_c0.xyw * foot_s;\n    out.foot_pu = foot_cu.xyw * foot_s;\n    out.foot_pv = foot_cv.xyw * foot_s;\n    return out;\n}",
        },
        Edit {
            what: "the isotropic Euclidean coverage footprint",
            from: "    let dux = dpdx(in.glyph_uv);\n    let duy = dpdy(in.glyph_uv);\n    let fw = max(\n        vec2<f32>(length(vec2<f32>(dux.x, duy.x)), length(vec2<f32>(dux.y, duy.y))),\n        vec2<f32>(1e-6),\n    );",
            to: "    let fw = foot_fwidth(in);",
        },
        Edit {
            what: "the emoji sheet's sampling gradients",
            from: "textureSample(emoji_tex, emoji_samp, in.emoji_uv, in.emoji_layer_clip.x)",
            to: "textureSampleGrad(emoji_tex, emoji_samp, in.emoji_uv, in.emoji_layer_clip.x, foot_emoji_ddx(in), foot_emoji_ddy(in))",
        },
    ];
    let mut out = src.to_string();
    for e in &edits {
        let n = out.matches(e.from).count();
        assert_eq!(
            n, 1,
            "analytic footprint: anchor for {} matched {n} times, not once:\n{}",
            e.what, e.from
        );
        out = out.replacen(e.from, e.to, 1);
    }
    out.push_str(FUNCTIONS);
    out
}

const FUNCTIONS: &str = r#"
// ── Analytic footprint (glyph-field footprint.rs, C35 2026-10-24) ──────────
// The fragment's pixel position as a function of its glyph_uv is the
// projective map p(u, v) = P0 + u·Pu + v·Pv, with (x, y, w) components in
// pixel units. Its Jacobian, inverted, is d(glyph_uv)/d(pixel).
// Columns: j[0] = d(uv)/dx, j[1] = d(uv)/dy.
fn foot_jacobian(in: VsOut) -> mat2x2<f32> {
    let p = in.foot_p0 + in.glyph_uv.x * in.foot_pu + in.glyph_uv.y * in.foot_pv;
    let w2 = p.z * p.z;
    let xu = (in.foot_pu.x * p.z - p.x * in.foot_pu.z) / w2;
    let xv = (in.foot_pv.x * p.z - p.x * in.foot_pv.z) / w2;
    let yu = (in.foot_pu.y * p.z - p.y * in.foot_pu.z) / w2;
    let yv = (in.foot_pv.y * p.z - p.y * in.foot_pv.z) / w2;
    let det = xu * yv - xv * yu;
    // An edge-on quad (det -> 0) gets a huge footprint, as hardware derivatives would; never inf/NaN.
    let inv = 1.0 / select(det, 1e-30, abs(det) < 1e-30);
    return mat2x2<f32>(vec2<f32>(yv, -yu) * inv, vec2<f32>(-xv, xu) * inv);
}

// Isotropic Euclidean pixel footprint matching length(vec2(dpdx, dpdy)) per UV axis.
fn foot_fwidth(in: VsOut) -> vec2<f32> {
    let j = foot_jacobian(in);
    return max(
        vec2<f32>(length(vec2<f32>(j[0].x, j[1].x)), length(vec2<f32>(j[0].y, j[1].y))),
        vec2<f32>(1e-6),
    );
}

// emoji_uv = (cell + inset + (u, 1 - v) · span) / layer_size (vs_glyph_core), so its
// gradients are glyph_uv's, scaled per axis and flipped in v.
fn foot_emoji_scale() -> vec2<f32> {
    return (vec2<f32>(atlas_params.cell_size) - vec2<f32>(1.0))
        / max(atlas_params.layer_size, vec2<f32>(1.0))
        * vec2<f32>(1.0, -1.0);
}

fn foot_emoji_ddx(in: VsOut) -> vec2<f32> {
    return foot_jacobian(in)[0] * foot_emoji_scale();
}

fn foot_emoji_ddy(in: VsOut) -> vec2<f32> {
    return foot_jacobian(in)[1] * foot_emoji_scale();
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = concat!(
        "    @location(7) @interpolate(flat) bg_color: vec4<f32>,\n",
        "};\n",
        "    var clip = camera.view_proj * vec4<f32>(world, 1.0);\n",
        "    out.bg_color = gbg;\n",
        "    return out;\n",
        "}\n",
        "    let dux = dpdx(in.glyph_uv);\n",
        "    let duy = dpdy(in.glyph_uv);\n",
        "    let fw = max(\n",
        "        vec2<f32>(length(vec2<f32>(dux.x, duy.x)), length(vec2<f32>(dux.y, duy.y))),\n",
        "        vec2<f32>(1e-6),\n",
        "    );\n",
        "textureSample(emoji_tex, emoji_samp, in.emoji_uv, in.emoji_layer_clip.x)\n",
    );

    #[test]
    fn every_anchor_is_replaced_and_the_helpers_appended() {
        let out = analytic_source(SRC);
        assert!(!out.contains("dpdx("), "hardware dpdx is gone");
        assert!(!out.contains("dpdy("), "hardware dpdy is gone");
        assert!(
            !out.contains("textureSample(emoji_tex"),
            "implicit-gradient sample is gone"
        );
        assert!(out.contains("foot_c0 = foot_clip - uv.x * foot_cu - uv.y * foot_cv"));
        assert!(out.contains("vec3<f32>(0.0, quad_h, 0.0)"));
        assert!(out.contains("atlas_params.cell_size"));
        assert!(out.contains("fn foot_jacobian("));
    }

    #[test]
    #[should_panic(expected = "matched 0 times")]
    fn a_missing_anchor_refuses() {
        analytic_source(&SRC.replace("dpdx(", "dpdxFine("));
    }
}
