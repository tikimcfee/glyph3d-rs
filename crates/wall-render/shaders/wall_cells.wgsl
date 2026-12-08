// wall_cells.wgsl — Terminal wall cell renderer (panel + border, fills, Slug ink,
// colour emoji, style lines, greek tier, and cursor).
//
// Drawn per terminal from its compact 16 B CellGpu buffer. Cell positions are
// derived in the vertex stage from instance_index (col = ii % cols, row = ii / cols),
// using snapped cell dimensions and exact corner selection so adjacent cells share
// edges bit-identically with zero cracks and zero overlap.
//
// Colour contract (review-carbon Risk 4):
//   - All colour inputs (cell fg/bg/ul, panel default_bg, border, cursor) are sRGB.
//   - Decoded with the exact IEC 61966-2-1 EOTF (not pow(2.2)) when rendering to an
//     sRGB target so dark terminal palettes round-trip with 0-LSB crush.
//   - Slug non-zero winding uses abs(coverage) so reverse-wound contours and
//     overlapping variable-font strokes fill cleanly.
//   - Analytic pixel-footprint Jacobian (glyph-field footprint.rs) replaces fwidth
//     everywhere so Apple TBDR GPUs never flicker and emoji sampling uses explicit
//     gradients cleanly inside mode branches.

const TEX_W: u32 = 1024u;
const MAX_CURVES: u32 = 512u;
const NO_CELL: u32 = 0xFFFFFFFFu;
const OFFSCREEN: vec4<f32> = vec4<f32>(2.0, 2.0, 2.0, 1.0);
const TAU: f32 = 6.28318530718;

const GREEK_BAR_LO: f32 = 0.27;
const GREEK_BAR_HI: f32 = 0.47;

const STYLE_DIM: u32 = 1u << 0u;
const STYLE_STRIKE: u32 = 1u << 1u;
const STYLE_OVERLINE: u32 = 1u << 2u;
const STYLE_UNDERLINE_SHIFT: u32 = 3u;
const STYLE_UNDERLINE_MASK: u32 = 7u << STYLE_UNDERLINE_SHIFT;
const STYLE_UNDERLINE_COLOR: u32 = 1u << 6u;
const STYLE_LINES: u32 = STYLE_STRIKE | STYLE_OVERLINE | STYLE_UNDERLINE_MASK;

const UNDERLINE_SINGLE: u32 = 1u;
const UNDERLINE_DOUBLE: u32 = 2u;
const UNDERLINE_CURLY: u32 = 3u;
const UNDERLINE_DOTTED: u32 = 4u;
const UNDERLINE_DASHED: u32 = 5u;

const CURSOR_VISIBLE: u32 = 1u << 0u;
const CURSOR_SOLID_BLOCK: u32 = 1u << 3u;

// Sub-layer Z offsets within one terminal (larger z = nearer in reverse-Z).
const Z_OFFSET_PANEL: f32 = -0.002;
const Z_OFFSET_FILL: f32 = -0.001;
const Z_OFFSET_CURSOR_BACK: f32 = -0.0005;
const Z_OFFSET_INK: f32 = 0.0;
const Z_OFFSET_CURSOR: f32 = 0.001;

struct WallFrameUniform {
    view_proj: mat4x4<f32>,
    viewport: vec2<f32>,
    cell_size: vec2<f32>,
    line_a: vec4<f32>,
    line_b: vec4<f32>,
    border_focused_color: vec4<f32>,
    border_unfocused_color: vec4<f32>,
    cursor_color: vec4<f32>,
    emoji_cell: vec2<u32>,
    emoji_cols: u32,
    emoji_rows: u32,
    emoji_layer: vec2<f32>,
    greek_px: f32,
    dim_alpha: f32,
    panel_padding: f32,
    panel_border_px: f32,
    border_focused_scale: f32,
    cursor_fill_alpha: f32,
    cursor_border_px: f32,
    target_is_srgb: u32,
    panel_corner_radius_px: f32,
    banded_slug: u32,
};

struct TerminalUniform {
    origin: vec2<f32>,
    z: f32,
    focused: u32,
    cols: u32,
    rows: u32,
    default_bg: u32,
    panel_opacity: f32,
    cursor_col: u32,
    cursor_row: u32,
    cursor_flags: u32,
    border_override: u32,
    scale: f32,
    cursor_color: u32,
    far_tint: u32,
    square_top: u32,
    // The panel's world size as the wall frames it; 0 = the screen's own.
    panel_size: vec2<f32>,
    // Optional panel padding scale separate from `scale` (for letterboxed scaled panels;
    // 0 = use `scale`).
    panel_pad_scale: f32,
    _pad3: u32,
};

struct CellGpu {
    glyph_and_flags: u32,
    fg: u32,
    bg: u32,
    ul: u32,
};

struct LabelGlyphGpu {
    rect: vec4<f32>,
    uv_clip: vec4<f32>,
    z: f32,
    glyph_id: u32,
    fg_rgba: u32,
    span_cols: u32,
};

@group(0) @binding(0) var<uniform> frame: WallFrameUniform;
@group(0) @binding(1) var glyphmap: texture_2d<u32>;
@group(0) @binding(2) var curves: texture_2d<u32>;
@group(0) @binding(3) var emoji_tex: texture_2d_array<f32>;
@group(0) @binding(4) var emoji_samp: sampler;

@group(1) @binding(0) var<uniform> term: TerminalUniform;
@group(1) @binding(1) var<storage, read> cells: array<CellGpu>;
@group(1) @binding(2) var<storage, read> label_glyphs: array<LabelGlyphGpu>;

fn quad_corner(vi: u32) -> vec2<f32> {
    var corners = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    return corners[vi];
}

fn unpack_rgba8(packed: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(packed & 0xFFu),
        f32((packed >> 8u) & 0xFFu),
        f32((packed >> 16u) & 0xFFu),
        f32((packed >> 24u) & 0xFFu),
    ) / 255.0;
}

fn resolved_cursor_color() -> vec4<f32> {
    let ov = unpack_rgba8(term.cursor_color);
    return select(frame.cursor_color, ov, ov.a > 0.0);
}

fn srgb_channel_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn linear_channel_to_srgb(l: f32) -> f32 {
    let clamped = max(l, 0.0);
    if clamped <= 0.0031308 {
        return clamped * 12.92;
    }
    return 1.055 * pow(clamped, 1.0 / 2.4) - 0.055;
}

fn srgb_to_output(srgb: vec3<f32>) -> vec3<f32> {
    if frame.target_is_srgb != 0u {
        return vec3<f32>(
            srgb_channel_to_linear(srgb.x),
            srgb_channel_to_linear(srgb.y),
            srgb_channel_to_linear(srgb.z),
        );
    }
    return srgb;
}

fn linear_to_output(lin: vec3<f32>) -> vec3<f32> {
    if frame.target_is_srgb != 0u {
        return lin;
    }
    return vec3<f32>(
        linear_channel_to_srgb(lin.x),
        linear_channel_to_srgb(lin.y),
        linear_channel_to_srgb(lin.z),
    );
}

fn rot90(v: vec2<f32>) -> vec2<f32> {
    return vec2<f32>(v.y, -v.x);
}

// Analytic quadratic Bezier coverage along the +X ray over pixel window [lo, lo + 1/inv_w].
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

// How much of pixel window [lo, lo + 1/inv] the interval [a, b] covers.
fn band_coverage(a: f32, b: f32, lo: f32, inv: f32) -> f32 {
    return clamp((b - lo) * inv, 0.0, 1.0) - clamp((a - lo) * inv, 0.0, 1.0);
}

// A pulse train (on while fract(u) < duty), box-filtered over a window of width d centred on u.
fn pulse_train(u: f32, duty: f32, d: f32) -> f32 {
    let a = u - 0.5 * d;
    let b = u + 0.5 * d;
    let fa = floor(a) * duty + min(fract(a), duty);
    let fb = floor(b) * duty + min(fract(b), duty);
    return (fb - fa) / max(d, 1e-6);
}

// Analytic Jacobian of screen pixels with respect to quad UV (works under both
// orthographic and perspective projections, immune to Apple TBDR fwidth flicker).
fn foot_jacobian(p0: vec3<f32>, pu: vec3<f32>, pv: vec3<f32>, uv: vec2<f32>) -> mat2x2<f32> {
    let p = p0 + uv.x * pu + uv.y * pv;
    let w2 = p.z * p.z;
    let xu = (pu.x * p.z - p.x * pu.z) / w2;
    let xv = (pv.x * p.z - p.x * pv.z) / w2;
    let yu = (pu.y * p.z - p.y * pu.z) / w2;
    let yv = (pv.y * p.z - p.y * pv.z) / w2;
    let det = xu * yv - xv * yu;
    let inv = 1.0 / select(det, 1e-30, abs(det) < 1e-30);
    return mat2x2<f32>(vec2<f32>(yv, -yu) * inv, vec2<f32>(-xv, xu) * inv);
}

// ── Pass 1: Background panel + screen-pixel border ──────────────────────────

struct PanelVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) fill_color: vec4<f32>,
    @location(2) @interpolate(flat) border_color: vec4<f32>,
    @location(3) @interpolate(flat) border_width_px: f32,
    @location(4) @interpolate(flat) foot_p0: vec3<f32>,
    @location(5) @interpolate(flat) foot_pu: vec3<f32>,
    @location(6) @interpolate(flat) foot_pv: vec3<f32>,
    // The text inset as a fraction of the panel's width and height.
    @location(7) @interpolate(flat) pad_uv: vec2<f32>,
    @location(8) @interpolate(flat) square_top: u32,
};

@vertex
fn vs_panel(@builtin(vertex_index) vi: u32) -> PanelVsOut {
    let c = quad_corner(vi);
    let cell_size = frame.cell_size * term.scale;
    let pad_scale = select(term.scale, term.panel_pad_scale, term.panel_pad_scale > 0.0);
    let pad = frame.panel_padding * pad_scale;
    let grid_w = f32(term.cols) * cell_size.x;
    let grid_h = f32(term.rows) * cell_size.y;
    // While a resize waits on the program's reflow, the wall's frame (not the
    // screen's old size) is the panel, anchored at its top-left.
    let framed = term.panel_size.x > 0.0 && term.panel_size.y > 0.0;
    let x0 = term.origin.x - pad;
    let x1 = select(term.origin.x + grid_w + pad, x0 + term.panel_size.x, framed);
    let y1 = term.origin.y + pad;
    let y0 = select(term.origin.y - grid_h - pad, y1 - term.panel_size.y, framed);
    let x = select(x0, x1, c.x > 0.5);
    let y = select(y0, y1, c.y > 0.5);
    let z = term.z + Z_OFFSET_PANEL;

    let clip = frame.view_proj * vec4<f32>(x, y, z, 1.0);
    let foot_cu = frame.view_proj * vec4<f32>(x1 - x0, 0.0, 0.0, 0.0);
    let foot_cv = frame.view_proj * vec4<f32>(0.0, y1 - y0, 0.0, 0.0);
    let foot_c0 = clip - c.x * foot_cu - c.y * foot_cv;
    let foot_scale = vec3<f32>(frame.viewport.x * 0.5, -frame.viewport.y * 0.5, 1.0);

    let bg = unpack_rgba8(term.default_bg);
    let fill_rgb = srgb_to_output(bg.rgb);
    let far_tint = unpack_rgba8(term.far_tint);
    let tinted_rgb = select(
        fill_rgb,
        mix(fill_rgb, srgb_to_output(far_tint.rgb), far_tint.a),
        far_tint.a > 0.0,
    );
    let is_focused = term.focused != 0u;
    var border_col = select(frame.border_unfocused_color, frame.border_focused_color, is_focused);
    if term.border_override != 0u {
        border_col = unpack_rgba8(term.border_override);
    }
    let border_w = frame.panel_border_px * select(1.0, frame.border_focused_scale, is_focused);

    var out: PanelVsOut;
    out.clip = clip;
    out.uv = c;
    out.fill_color = vec4<f32>(tinted_rgb, term.panel_opacity);
    out.border_color = vec4<f32>(srgb_to_output(border_col.rgb), border_col.a);
    out.border_width_px = border_w;
    out.foot_p0 = foot_c0.xyw * foot_scale;
    out.foot_pu = foot_cu.xyw * foot_scale;
    out.foot_pv = foot_cv.xyw * foot_scale;
    out.pad_uv = vec2<f32>(pad / max(x1 - x0, 1e-6), pad / max(y1 - y0, 1e-6));
    out.square_top = term.square_top;
    return out;
}

@fragment
fn fs_panel(in: PanelVsOut) -> @location(0) vec4<f32> {
    let j = foot_jacobian(in.foot_p0, in.foot_pu, in.foot_pv, in.uv);
    let fw = max(abs(j[0]) + abs(j[1]), vec2<f32>(1e-6));
    let edge = vec2<f32>(0.5) - abs(in.uv - vec2<f32>(0.5));
    let edge_px = edge / fw;
    // Rounded corners (the wall's `cornerRadius`): never more than a quarter of
    // the panel on screen, nor more than the text inset allows (a corner cell
    // stays inside the curve up to ~3.4 insets), and none on a top a title bar covers.
    let size_px = vec2<f32>(1.0) / fw;
    let pad_px = in.pad_uv * size_px;
    let r_max = min(0.25 * min(size_px.x, size_px.y), 3.0 * min(pad_px.x, pad_px.y));
    let covered_top = in.square_top != 0u && in.uv.y > 0.5;
    let r = select(clamp(frame.panel_corner_radius_px, 0.0, r_max), 0.0, covered_top);
    let q = vec2<f32>(r) - edge_px;
    let dist_px = -(length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r);
    let cover = select(1.0, clamp(dist_px + 0.5, 0.0, 1.0), r > 0.0);
    if cover <= 0.0 {
        discard;
    }
    let w = in.border_width_px;
    let band = select(0.0, 1.0 - smoothstep(w - 0.5, w + 0.5, dist_px), w > 0.0);
    let rim = band * in.border_color.a;

    let final_rgb = mix(in.fill_color.rgb, in.border_color.rgb, rim);
    let final_alpha = max(in.fill_color.a, rim) * cover;
    return vec4<f32>(final_rgb * final_alpha, final_alpha);
}

// ── Pass 2: Per-cell background fills ───────────────────────────────────────

struct FillVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) @interpolate(flat) fill_pre: vec4<f32>,
};

@vertex
fn vs_fill(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> FillVsOut {
    var out: FillVsOut;
    let cell = cells[ii];
    let bg = unpack_rgba8(cell.bg);
    if bg.a <= 0.0 {
        out.clip = OFFSCREEN;
        out.fill_pre = vec4<f32>(0.0);
        return out;
    }
    let col = ii % term.cols;
    let row = ii / term.cols;
    let c = quad_corner(vi);
    let cell_size = frame.cell_size * term.scale;
    let x = select(
        term.origin.x + f32(col) * cell_size.x,
        term.origin.x + f32(col + 1u) * cell_size.x,
        c.x > 0.5,
    );
    let y = select(
        term.origin.y - f32(row + 1u) * cell_size.y,
        term.origin.y - f32(row) * cell_size.y,
        c.y > 0.5,
    );
    let z = term.z + Z_OFFSET_FILL;
    out.clip = frame.view_proj * vec4<f32>(x, y, z, 1.0);
    out.fill_pre = vec4<f32>(srgb_to_output(bg.rgb) * bg.a, bg.a);
    return out;
}

@fragment
fn fs_fill(in: FillVsOut) -> @location(0) vec4<f32> {
    return in.fill_pre;
}

// ── Pass 3: Cell ink (Slug outlines, sprites, colour emoji) + style lines ───

struct InkVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) glyph_uv: vec2<f32>,
    @location(1) @interpolate(flat) fg_out: vec4<f32>,
    @location(2) @interpolate(flat) decor_out: vec3<f32>,
    // x: curve_start, y: curve_count, z: mode | (glyph_arg << 8) | (style << 16), w: emoji_layer
    @location(3) @interpolate(flat) glyph_meta: vec4<u32>,
    // x: quad_w / cell_w, y: cell_w / cell_h (cell aspect), z: span_cols, w: quad_w / cell_h (emoji aspect)
    @location(4) @interpolate(flat) cell_info: vec4<f32>,
    @location(5) @interpolate(flat) emoji_cell_xy: vec2<f32>,
    @location(6) @interpolate(flat) foot_p0: vec3<f32>,
    @location(7) @interpolate(flat) foot_pu: vec3<f32>,
    @location(8) @interpolate(flat) foot_pv: vec3<f32>,
};

@vertex
fn vs_ink(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> InkVsOut {
    var out: InkVsOut;
    let cell = cells[ii];
    let glyph_id = cell.glyph_and_flags & 0xFFFFu;
    let style = (cell.glyph_and_flags >> 16u) & 0x7Fu;
    let span_cols = (cell.glyph_and_flags >> 24u) & 0x3u;

    if span_cols == 0u {
        out.clip = OFFSCREEN;
        return out;
    }

    let has_lines = (style & STYLE_LINES) != 0u;
    if glyph_id == 0u && !has_lines {
        out.clip = OFFSCREEN;
        return out;
    }

    var curve_start = 0u;
    var curve_count = 0u;
    var mode = 2u; // blank
    var glyph_arg = 0u;
    if glyph_id != 0u {
        let info = textureLoad(glyphmap, vec2<i32>(i32(glyph_id % TEX_W), i32(glyph_id / TEX_W)), 0);
        curve_start = info.x;
        curve_count = info.y;
        mode = info.z;
        glyph_arg = info.w;
        if mode == 1u && glyph_arg == NO_CELL {
            mode = 2u;
        }
    }

    let has_ink = mode == 1u || (mode != 2u && curve_count > 0u);
    if !has_ink && !has_lines {
        out.clip = OFFSCREEN;
        return out;
    }

    let col = ii % term.cols;
    let row = ii / term.cols;
    let c = quad_corner(vi);
    let cell_size = frame.cell_size * term.scale;
    let span_w = f32(span_cols) * cell_size.x;
    let quad_w = select(span_w, max(span_w, cell_size.y), mode == 1u);

    let x0 = term.origin.x + f32(col) * cell_size.x;
    let exact_span_right = term.origin.x + f32(col + span_cols) * cell_size.x;
    let raw_x1 = select(x0 + quad_w, exact_span_right, quad_w == span_w);
    let grid_right = term.origin.x + f32(term.cols) * cell_size.x;
    let clipped = raw_x1 > grid_right;
    let uv_x_hi = select(1.0, clamp((grid_right - x0) / max(raw_x1 - x0, 1e-6), 0.0, 1.0), clipped);

    let y0 = term.origin.y - f32(row + 1u) * cell_size.y;
    let y1 = term.origin.y - f32(row) * cell_size.y;
    let z = term.z + Z_OFFSET_INK;

    let foot_cu = frame.view_proj * vec4<f32>(raw_x1 - x0, 0.0, 0.0, 0.0);
    let foot_cv = frame.view_proj * vec4<f32>(0.0, y1 - y0, 0.0, 0.0);

    var u0 = 0.0;
    var u1 = uv_x_hi;
    var v0 = 0.0;
    var v1 = 1.0;
    if frame.banded_slug != 0u && mode == 0u && curve_count > 0u && !has_lines {
        let base_clip = frame.view_proj * vec4<f32>(x0, y0, z, 1.0);
        let row_px_est = length(foot_cv.xy * frame.viewport * 0.5) / max(abs(base_clip.w), 1e-4);
        if frame.greek_px <= 0.0 || row_px_est > frame.greek_px * 1.5 {
            let bx0 = f32(glyph_arg & 0xFFu) / 255.0;
            let by0 = f32((glyph_arg >> 8u) & 0xFFu) / 255.0;
            let bx1 = f32((glyph_arg >> 16u) & 0xFFu) / 255.0;
            let by1 = f32((glyph_arg >> 24u) & 0xFFu) / 255.0;
            let pad = max(0.04, 2.0 / max(row_px_est, 1.0));
            u0 = clamp(bx0 - pad, 0.0, uv_x_hi);
            u1 = clamp(bx1 + pad, u0, uv_x_hi);
            v0 = clamp(by0 - pad, 0.0, 1.0);
            v1 = clamp(by1 + pad, v0, 1.0);
        }
    }
    let uv = vec2<f32>(mix(u0, u1, c.x), mix(v0, v1, c.y));
    let x = mix(x0, raw_x1, uv.x);
    let y = mix(y0, y1, uv.y);

    let clip = frame.view_proj * vec4<f32>(x, y, z, 1.0);
    let foot_c0 = clip - uv.x * foot_cu - uv.y * foot_cv;
    let foot_scale = vec3<f32>(frame.viewport.x * 0.5, -frame.viewport.y * 0.5, 1.0);

    var emoji_cell_xy = vec2<f32>(0.0);
    var emoji_layer = 0u;
    if mode == 1u {
        let cols = max(frame.emoji_cols, 1u);
        let per_layer = max(cols * frame.emoji_rows, 1u);
        emoji_layer = glyph_arg / per_layer;
        let rem = glyph_arg % per_layer;
        emoji_cell_xy = vec2<f32>(f32(rem % cols), f32(rem / cols))
            * vec2<f32>(frame.emoji_cell);
    }

    let solid_block = (term.cursor_flags & CURSOR_SOLID_BLOCK) != 0u;
    let under_cursor = solid_block
        && row == term.cursor_row
        && col <= term.cursor_col
        && term.cursor_col < col + span_cols;

    let raw_fg = unpack_rgba8(cell.fg).rgb;
    var fg_rgb = raw_fg;
    var cell_style = style;
    let cell_bg_rgba = unpack_rgba8(cell.bg);
    let cell_bg = select(unpack_rgba8(term.default_bg).rgb, cell_bg_rgba.rgb, cell_bg_rgba.a > 0.0);
    if under_cursor {
        let cursor_rgb = resolved_cursor_color().rgb;
        let diff = abs(cell_bg - cursor_rgb);
        // Ghostty cursor-text default: draw the glyph over a solid block cursor in the
        // cell's background colour, falling back to cell fg only on colour collision so
        // inverse cells stay readable.
        fg_rgb = select(cell_bg, raw_fg, max(diff.x, max(diff.y, diff.z)) < 0.05);
        cell_style = cell_style & (~STYLE_DIM);
    }
    var decor_srgb = select(fg_rgb, unpack_rgba8(cell.ul).rgb, (cell_style & STYLE_UNDERLINE_COLOR) != 0u);
    var fg_alpha = 1.0;
    if (cell_style & STYLE_DIM) != 0u && frame.target_is_srgb != 0u && mode != 1u {
        // The JS wall (WebGL2 sRGB canvas, docs/architecture/rendering.md "Colour")
        // blends SGR 2 dim ink and lines in gamma/sRGB space (uDimAlpha = 0.5).
        // Linear blending alpha = 0.5 into an *_Srgb target lands ~0.75 in sRGB on
        // dark panels and washes out dim-inverse text. Mix toward cell_bg in sRGB
        // here so both light-on-dark and dark-on-light dim match the browser wall.
        let dim = clamp(frame.dim_alpha, 0.0, 1.0);
        if dim <= 0.0 {
            fg_alpha = 0.0;
        } else {
            fg_rgb = mix(cell_bg, fg_rgb, dim);
            decor_srgb = mix(cell_bg, decor_srgb, dim);
            cell_style = cell_style & (~STYLE_DIM);
        }
    }
    var sprite_arg = glyph_arg;
    if mode == 3u && sprite_arg < 255u && frame.target_is_srgb != 0u {
        // Same sRGB-vs-linear blending rule for shade sprites (░ 25%, ▒ 50%, ▓ 75%,
        // legacy half-shades): blending 25% coverage linearly on an *_Srgb target
        // inflates ░ from ~58 to 109 and compresses the ░▒▓█ ramp into light grey.
        let shade_bg = select(cell_bg, resolved_cursor_color().rgb, under_cursor);
        fg_rgb = mix(shade_bg, fg_rgb, f32(sprite_arg) / 255.0);
        sprite_arg = 255u;
    }
    let fg_srgb = vec4<f32>(fg_rgb, fg_alpha);

    let visible_span_cols = min(span_cols, term.cols - col);

    // For `mode == 1` (emoji), `meta_w` is `emoji_layer`; for `mode == 0` (outline),
    // it carries the packed u8 bbox from `glyphmap.w`; for `mode == 3` (sprite), full cell `[0,1]^2`.
    let meta_w = select(
        select(0xFFFF0000u, glyph_arg, mode == 0u),
        emoji_layer,
        mode == 1u,
    );
    out.clip = clip;
    out.glyph_uv = uv;
    out.fg_out = vec4<f32>(srgb_to_output(fg_srgb.rgb), fg_srgb.a);
    out.decor_out = srgb_to_output(decor_srgb);
    out.glyph_meta = vec4<u32>(
        curve_start,
        curve_count,
        (mode & 0xFFu) | ((sprite_arg & 0xFFu) << 8u) | ((cell_style & 0xFFu) << 16u),
        meta_w,
    );
    out.cell_info = vec4<f32>(
        quad_w / max(cell_size.x, 1e-6),
        cell_size.x / max(cell_size.y, 1e-6),
        f32(visible_span_cols),
        quad_w / max(cell_size.y, 1e-6),
    );
    out.emoji_cell_xy = emoji_cell_xy;
    out.foot_p0 = foot_c0.xyw * foot_scale;
    out.foot_pu = foot_cu.xyw * foot_scale;
    out.foot_pv = foot_cv.xyw * foot_scale;
    return out;
}

// Non-terminal text labels (title bars, group headers, map labels) routed through
// the exact same Slug/emoji/greek fragment shader (fs_ink).
@vertex
fn vs_label(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> InkVsOut {
    var out: InkVsOut;
    let g = label_glyphs[ii];
    if g.glyph_id == 0u {
        out.clip = OFFSCREEN;
        return out;
    }

    let info = textureLoad(
        glyphmap,
        vec2<i32>(i32(g.glyph_id % TEX_W), i32(g.glyph_id / TEX_W)),
        0,
    );
    let curve_start = info.x;
    let curve_count = info.y;
    var mode = info.z;
    let glyph_arg = info.w;
    if mode == 1u && glyph_arg == NO_CELL {
        mode = 2u;
    }
    let has_ink = mode == 1u || (mode != 2u && curve_count > 0u);
    if !has_ink {
        out.clip = OFFSCREEN;
        return out;
    }

    let c = quad_corner(vi);
    let uv = vec2<f32>(
        mix(g.uv_clip.x, g.uv_clip.z, c.x),
        mix(g.uv_clip.y, g.uv_clip.w, c.y),
    );
    let x0 = g.rect.x;
    let y0 = g.rect.y;
    let x1 = g.rect.z;
    let y1 = g.rect.w;
    let x = mix(x0, x1, uv.x);
    let y = mix(y0, y1, uv.y);

    let clip = frame.view_proj * vec4<f32>(x, y, g.z, 1.0);
    let foot_cu = frame.view_proj * vec4<f32>(x1 - x0, 0.0, 0.0, 0.0);
    let foot_cv = frame.view_proj * vec4<f32>(0.0, y1 - y0, 0.0, 0.0);
    let foot_c0 = clip - uv.x * foot_cu - uv.y * foot_cv;
    let foot_scale = vec3<f32>(frame.viewport.x * 0.5, -frame.viewport.y * 0.5, 1.0);

    var emoji_cell_xy = vec2<f32>(0.0);
    var emoji_layer = 0u;
    if mode == 1u {
        let cols = max(frame.emoji_cols, 1u);
        let per_layer = max(cols * frame.emoji_rows, 1u);
        emoji_layer = glyph_arg / per_layer;
        let rem = glyph_arg % per_layer;
        emoji_cell_xy = vec2<f32>(f32(rem % cols), f32(rem / cols))
            * vec2<f32>(frame.emoji_cell);
    }

    let quad_w = max(x1 - x0, 1e-6);
    let quad_h = max(y1 - y0, 1e-6);
    let fg_srgb = unpack_rgba8(g.fg_rgba);

    let meta_w = select(
        select(0xFFFF0000u, glyph_arg, mode == 0u),
        emoji_layer,
        mode == 1u,
    );
    let fg_rgb_out = srgb_to_output(fg_srgb.rgb);
    out.clip = clip;
    out.glyph_uv = uv;
    out.fg_out = vec4<f32>(fg_rgb_out, fg_srgb.a);
    out.decor_out = fg_rgb_out;
    out.glyph_meta = vec4<u32>(
        curve_start,
        curve_count,
        (mode & 0xFFu) | ((glyph_arg & 0xFFu) << 8u),
        meta_w,
    );
    out.cell_info = vec4<f32>(
        f32(max(g.span_cols, 1u)),
        quad_w / (f32(max(g.span_cols, 1u)) * quad_h),
        f32(max(g.span_cols, 1u)),
        quad_w / quad_h,
    );
    out.emoji_cell_xy = emoji_cell_xy;
    out.foot_p0 = foot_c0.xyw * foot_scale;
    out.foot_pu = foot_cu.xyw * foot_scale;
    out.foot_pv = foot_cv.xyw * foot_scale;
    return out;
}

@fragment
fn fs_ink(in: InkVsOut) -> @location(0) vec4<f32> {
    let j = foot_jacobian(in.foot_p0, in.foot_pu, in.foot_pv, in.glyph_uv);
    let fw = max(abs(j[0]) + abs(j[1]), vec2<f32>(1e-6));

    let curve_start = in.glyph_meta.x;
    let curve_count = in.glyph_meta.y;
    let mode = in.glyph_meta.z & 0xFFu;
    let glyph_arg = (in.glyph_meta.z >> 8u) & 0xFFu;
    let style = (in.glyph_meta.z >> 16u) & 0xFFu;
    let emoji_layer = in.glyph_meta.w;

    let fg = in.fg_out.rgb;
    var ink = fg;
    var cov = 0.0;

    let greek = frame.greek_px > 0.0 && (1.0 / fw.y) < frame.greek_px;

    if mode == 1u {
        // Bitmap colour emoji, centred vertically and horizontally at its native
        // bitmap aspect ratio (136x128 = 1.0625) with ~8% top/bottom breathing room
        // (matching `EmojiRasterWorker.js`'s 0.82*cellPx centred rasterization so
        // emoji stay aspect-true and never crash into adjacent rows or cell fills).
        let cell_f = vec2<f32>(frame.emoji_cell);
        let tex_aspect = cell_f.x / max(cell_f.y, 1.0);
        let emoji_h = 0.84;
        let emoji_w = emoji_h * tex_aspect;
        let quad_aspect = in.cell_info.w;
        let local_x = (in.glyph_uv.x * quad_aspect - 0.5 * (quad_aspect - emoji_w)) / emoji_w;
        let local_y = (in.glyph_uv.y - 0.5 * (1.0 - emoji_h)) / emoji_h;
        if local_x >= 0.0 && local_x <= 1.0 && local_y >= 0.0 && local_y <= 1.0
            && frame.emoji_cols > 0u && frame.emoji_rows > 0u
        {
            let uv_scale = vec2<f32>(quad_aspect / emoji_w, -1.0 / emoji_h);
            let dx_tex = j[0] * cell_f * uv_scale;
            let dy_tex = j[1] * cell_f * uv_scale;
            // Half-texel inset scaled to the sampled mip level (capped at mip 3 = 8x)
            // prevents bilinear/trilinear neighbor-cell bleed in the sparse emoji grid.
            let mip_scale = clamp(max(length(dx_tex), length(dy_tex)), 1.0, 8.0);
            let inset = vec2<f32>(0.5 * mip_scale);
            let span = max(cell_f - 2.0 * inset, vec2<f32>(1.0));
            let emoji_uv = (in.emoji_cell_xy + inset + vec2<f32>(local_x, 1.0 - local_y) * span)
                / frame.emoji_layer;
            let grad_scale = (span / frame.emoji_layer) * uv_scale;
            let texel = textureSampleGrad(
                emoji_tex,
                emoji_samp,
                emoji_uv,
                emoji_layer,
                j[0] * grad_scale,
                j[1] * grad_scale,
            );
            ink = linear_to_output(texel.rgb);
            cov = texel.a;
        }
    } else if mode != 2u && curve_count > 0u {
        let is_sprite = mode == 3u;
        if greek && !is_sprite {
            let y_cov = clamp((in.glyph_uv.y - GREEK_BAR_LO) / fw.y + 0.5, 0.0, 1.0)
                - clamp((in.glyph_uv.y - GREEK_BAR_HI) / fw.y + 0.5, 0.0, 1.0);
            let x_cov = clamp(in.glyph_uv.x / fw.x + 0.5, 0.0, 1.0)
                - clamp((in.glyph_uv.x - 1.0) / fw.x + 0.5, 0.0, 1.0);
            cov = clamp(x_cov * y_cov, 0.0, 1.0);
        } else {
            var at = in.glyph_uv;
            var lo = at - 0.5 * fw;
            var hi = at + 0.5 * fw;
            if is_sprite {
                lo = max(lo, vec2<f32>(0.0));
                hi = min(hi, vec2<f32>(1.0));
                at = clamp(at, vec2<f32>(1e-4), vec2<f32>(1.0 - 1e-4));
            }
            let inv_w = vec2<f32>(1.0) / max(hi - lo, vec2<f32>(1e-6));
            let lo_abs = lo;
            lo = lo - at;

            var coverage = 0.0;
            if frame.banded_slug != 0u {
                let bbox_packed = in.glyph_meta.w;
                let bx0 = f32(bbox_packed & 0xFFu) / 255.0;
                let by0 = f32((bbox_packed >> 8u) & 0xFFu) / 255.0;
                let bx1 = f32((bbox_packed >> 16u) & 0xFFu) / 255.0;
                let by1 = f32((bbox_packed >> 24u) & 0xFFu) / 255.0;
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

                    let bh = max(by1 - by0, 1.0 / 255.0);
                    let hb = u32(clamp(floor((at.y - by0) / bh * 4.0), 0.0, 3.0));
                    let h_entry = select(
                        select(h_hdr.x, h_hdr.y, hb == 1u),
                        select(h_hdr.z, h_hdr.w, hb == 3u),
                        hb >= 2u,
                    );
                    let h_start = data_base + (h_entry & 0xFFFFu);
                    let h_cnt = min(h_entry >> 16u, MAX_CURVES);
                    for (var i = 0u; i < h_cnt; i = i + 1u) {
                        let ci = h_start + i;
                        let t = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
                        let max_x = f32(t.w & 0xFFFFu) / 65535.0;
                        if max_x <= lo_abs.x {
                            break;
                        }
                        let p0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0 - at;
                        let p1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0 - at;
                        let p2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0 - at;
                        coverage += compute_coverage(lo.x, inv_w.x, p0, p1, p2);
                    }

                    let bw = max(bx1 - bx0, 1.0 / 255.0);
                    let vb = u32(clamp(floor((at.x - bx0) / bw * 4.0), 0.0, 3.0));
                    let v_entry = select(
                        select(v_hdr.x, v_hdr.y, vb == 1u),
                        select(v_hdr.z, v_hdr.w, vb == 3u),
                        vb >= 2u,
                    );
                    let v_start = data_base + (v_entry & 0xFFFFu);
                    let v_cnt = min(v_entry >> 16u, MAX_CURVES);
                    for (var i = 0u; i < v_cnt; i = i + 1u) {
                        let ci = v_start + i;
                        let t = textureLoad(curves, vec2<i32>(i32(ci % TEX_W), i32(ci / TEX_W)), 0);
                        let max_y = f32(t.w >> 16u) / 65535.0;
                        if max_y <= lo_abs.y {
                            break;
                        }
                        let p0 = vec2<f32>(f32(t.x & 0xFFFFu), f32(t.x >> 16u)) / 65535.0 - at;
                        let p1 = vec2<f32>(f32(t.y & 0xFFFFu), f32(t.y >> 16u)) / 65535.0 - at;
                        let p2 = vec2<f32>(f32(t.z & 0xFFFFu), f32(t.z >> 16u)) / 65535.0 - at;
                        coverage += compute_coverage(lo.y, inv_w.y, rot90(p0), rot90(p1), rot90(p2));
                    }
                }
            } else {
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
            }
            // Non-zero winding rule in either contour orientation (review-carbon Risk 4).
            cov = clamp(abs(coverage) * 0.5, 0.0, 1.0);
            if is_sprite {
                cov *= f32(glyph_arg) / 255.0;
            }
        }
    }

    // Premultiplied composite: underline -> strikethrough/overline -> glyph ink.
    var pre = vec3<f32>(0.0);
    var alpha = 0.0;

    if !greek && (style & STYLE_LINES) != 0u {
        let x = in.glyph_uv.x * in.cell_info.x;
        let dx = fw.x * in.cell_info.x;
        let in_cell = step(x, in.cell_info.z + 0.5 * dx);
        let y = in.glyph_uv.y;
        let lo = max(y - 0.5 * fw.y, 0.0);
        let inv = 1.0 / max(min(y + 0.5 * fw.y, 1.0) - lo, 1e-6);
        let t = max(frame.line_a.y, fw.y);
        let h = 0.5 * t;

        let ul = (style >> STYLE_UNDERLINE_SHIFT) & 7u;
        var ul_cov = 0.0;
        if ul == UNDERLINE_SINGLE || ul == UNDERLINE_DOTTED || ul == UNDERLINE_DASHED {
            let c = max(frame.line_a.x, h);
            ul_cov = band_coverage(c - h, c + h, lo, inv);
            if ul == UNDERLINE_DOTTED {
                let dots = max(1.0, floor(in.cell_info.y / (2.0 * t) + 0.5));
                ul_cov *= pulse_train(x * dots, 0.5, dx * dots);
            } else if ul == UNDERLINE_DASHED {
                ul_cov *= pulse_train(x + 1.0 / 3.0, 2.0 / 3.0, dx);
            }
        } else if ul == UNDERLINE_DOUBLE {
            let c0 = max(frame.line_b.x, h);
            let c1 = max(frame.line_b.y, c0 + 2.0 * t);
            ul_cov = band_coverage(c0 - h, c0 + h, lo, inv)
                + band_coverage(c1 - h, c1 + h, lo, inv);
        } else if ul == UNDERLINE_CURLY {
            let amp = select(0.0, max(frame.line_b.w, 0.5 * fw.y), frame.line_b.w > 0.0);
            let w = TAU * x;
            let cy = max(frame.line_b.z, amp + h) + amp * sin(w);
            let slope = amp * TAU * cos(w) * dx / fw.y;
            let dist = abs(y - cy) / fw.y / sqrt(1.0 + slope * slope);
            ul_cov = clamp(0.5 + h / fw.y - dist, 0.0, 1.0);
        }
        ul_cov = clamp(ul_cov, 0.0, 1.0) * in_cell;
        pre = in.decor_out * ul_cov;
        alpha = ul_cov;

        var line_cov = 0.0;
        if (style & STYLE_STRIKE) != 0u {
            line_cov = band_coverage(frame.line_a.z - h, frame.line_a.z + h, lo, inv);
        }
        if (style & STYLE_OVERLINE) != 0u {
            line_cov = max(line_cov, band_coverage(1.0 - t, 1.0, lo, inv));
        }
        line_cov *= in_cell;
        pre = fg * line_cov + pre * (1.0 - line_cov);
        alpha = line_cov + alpha * (1.0 - line_cov);
    }

    pre = ink * cov + pre * (1.0 - cov);
    alpha = cov + alpha * (1.0 - cov);

    let keep = in.fg_out.a * select(1.0, frame.dim_alpha, (style & STYLE_DIM) != 0u);
    alpha *= keep;
    if alpha <= 0.0 {
        discard;
    }
    return vec4<f32>(pre * keep, alpha);
}

// ── Pass 4: Cursor (block, bar, underline; hollow when unfocused) ───────────

struct CursorVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) foot_p0: vec3<f32>,
    @location(2) @interpolate(flat) foot_pu: vec3<f32>,
    @location(3) @interpolate(flat) foot_pv: vec3<f32>,
    @location(4) @interpolate(flat) cursor_out: vec4<f32>,
};

@vertex
fn vs_cursor(@builtin(vertex_index) vi: u32) -> CursorVsOut {
    var out: CursorVsOut;
    if (term.cursor_flags & CURSOR_VISIBLE) == 0u || term.cursor_col >= term.cols || term.cursor_row >= term.rows {
        out.clip = OFFSCREEN;
        return out;
    }
    let solid_block = (term.cursor_flags & CURSOR_SOLID_BLOCK) != 0u;
    let span_cols = min(max((term.cursor_flags >> 4u) & 3u, 1u), term.cols - term.cursor_col);
    let c = quad_corner(vi);
    let cell_size = frame.cell_size * term.scale;
    let x0 = term.origin.x + f32(term.cursor_col) * cell_size.x;
    let x1 = term.origin.x + f32(term.cursor_col + span_cols) * cell_size.x;
    let y0 = term.origin.y - f32(term.cursor_row + 1u) * cell_size.y;
    let y1 = term.origin.y - f32(term.cursor_row) * cell_size.y;
    let x = select(x0, x1, c.x > 0.5);
    let y = select(y0, y1, c.y > 0.5);
    let z = term.z + select(Z_OFFSET_CURSOR, Z_OFFSET_CURSOR_BACK, solid_block);

    let clip = frame.view_proj * vec4<f32>(x, y, z, 1.0);
    let foot_cu = frame.view_proj * vec4<f32>(x1 - x0, 0.0, 0.0, 0.0);
    let foot_cv = frame.view_proj * vec4<f32>(0.0, y1 - y0, 0.0, 0.0);
    let foot_c0 = clip - c.x * foot_cu - c.y * foot_cv;
    let foot_scale = vec3<f32>(frame.viewport.x * 0.5, -frame.viewport.y * 0.5, 1.0);
    let cursor_col = resolved_cursor_color();

    out.clip = clip;
    out.uv = c;
    out.foot_p0 = foot_c0.xyw * foot_scale;
    out.foot_pu = foot_cu.xyw * foot_scale;
    out.foot_pv = foot_cv.xyw * foot_scale;
    out.cursor_out = vec4<f32>(srgb_to_output(cursor_col.rgb), cursor_col.a);
    return out;
}

@fragment
fn fs_cursor(in: CursorVsOut) -> @location(0) vec4<f32> {
    let j = foot_jacobian(in.foot_p0, in.foot_pu, in.foot_pv, in.uv);
    let fw = max(abs(j[0]) + abs(j[1]), vec2<f32>(1e-6));
    let cell_px = vec2<f32>(1.0) / fw;
    let px_pos = in.uv * cell_px;

    let focused = term.focused != 0u;
    let shape = (term.cursor_flags >> 1u) & 3u;
    var cov = 0.0;

    if !focused {
        // Hollow crisp screen-pixel outline when unfocused (leaves glyph untouched).
        let edge_px = min(px_pos, cell_px - px_pos);
        let dist_px = min(edge_px.x, edge_px.y);
        let bw = frame.cursor_border_px;
        cov = 1.0 - smoothstep(bw - 0.5, bw + 0.5, dist_px);
    } else if shape == 1u {
        // Bar cursor on the left edge of the cell (leaves glyph untouched).
        let bar_w = max(2.0, cell_px.x * 0.14);
        cov = 1.0 - smoothstep(bar_w - 0.5, bar_w + 0.5, px_pos.x);
    } else if shape == 2u {
        // Underline cursor along the bottom edge of the cell (leaves glyph untouched).
        let ul_h = max(2.0, cell_px.y * 0.12);
        cov = 1.0 - smoothstep(ul_h - 0.5, ul_h + 0.5, px_pos.y);
    } else {
        // Focused block cursor: solid fill drawn behind ink (vs_ink draws glyph in cell bg).
        cov = frame.cursor_fill_alpha;
    }

    let alpha = cov * in.cursor_out.a;
    if alpha <= 0.0 {
        discard;
    }
    return vec4<f32>(in.cursor_out.rgb * alpha, alpha);
}
