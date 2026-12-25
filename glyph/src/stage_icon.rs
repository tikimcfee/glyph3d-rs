//! Pure-Rust procedural 1024x1024 RGBA8 macOS app icon generator for Glyph3D Stage.
//!
//! Ported from the retired `tools/gen_stage_icon.py` so `cargo glyph bundle` and
//! `cargo glyph install` have zero Python subprocess dependency. Renders an Apple HIG-proportioned
//! dark slate squircle with Stage's signature glowing cyan/blue border and 3-column tiled window
//! strip silhouette, matching the former Python generator pixel-for-pixel.

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;

#[inline]
fn clamp01(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

#[inline]
fn round_u8(v: f64) -> u8 {
    ((v + 0.5) as i64).clamp(0, 255) as u8
}

/// Write an 8-bit non-interlaced RGBA PNG using the `png` crate.
pub(crate) fn write_rgba_png(
    path: &Path,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let file = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| format!("{}: {e}", path.display()))
}

struct Canvas {
    size: usize,
    buf: Vec<u8>,
}

impl Canvas {
    fn new(size: usize) -> Self {
        Self {
            size,
            buf: vec![0u8; size * size * 4],
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "procedural icon geometry helper takes explicit bounds and color"
    )]
    fn add_glow_rect(
        &mut self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        radius: f64,
        spread: f64,
        color: (f64, f64, f64),
        strength: f64,
    ) {
        let s = self.size;
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hw = 0.5 * (x1 - x0) - radius;
        let hh = 0.5 * (y1 - y0) - radius;
        let pad = spread + 2.0;
        let ix0 = (x0 - pad).floor().max(0.0) as usize;
        let iy0 = (y0 - pad).floor().max(0.0) as usize;
        let ix1 = ((x1 + pad).ceil().max(0.0) as usize).min(s);
        let iy1 = ((y1 + pad).ceil().max(0.0) as usize).min(s);
        let (cr, cg, cb) = color;
        let inv_spread = 1.0 / spread.max(1.0);
        let buf = &mut self.buf;
        for y in iy0..iy1 {
            let dy = ((y as f64 + 0.5) - cy).abs() - hh;
            let oy = dy.max(0.0);
            let oy2 = oy * oy;
            let row = y * s * 4;
            for x in ix0..ix1 {
                let dx = ((x as f64 + 0.5) - cx).abs() - hw;
                let ox = dx.max(0.0);
                let outside = (ox * ox + oy2).sqrt();
                let inside = dx.max(dy).min(0.0);
                let d = outside + inside - radius;
                if d >= spread || d < -2.0 {
                    continue;
                }
                let t = if d < 0.0 {
                    1.0
                } else {
                    let u = 1.0 - d * inv_spread;
                    u * u * u
                };
                let a = strength * t;
                if a <= 0.002 {
                    continue;
                }
                let idx = row + x * 4;
                let br = f64::from(buf[idx]);
                let bg = f64::from(buf[idx + 1]);
                let bb = f64::from(buf[idx + 2]);
                buf[idx] = round_u8(br + (cr - br * (cr / 255.0)) * a);
                buf[idx + 1] = round_u8(bg + (cg - bg * (cg / 255.0)) * a);
                buf[idx + 2] = round_u8(bb + (cb - bb * (cb / 255.0)) * a);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "procedural icon geometry helper takes explicit bounds, gradient, and clip"
    )]
    fn fill_rrect(
        &mut self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        radius: f64,
        top_color: (f64, f64, f64),
        bot_color: Option<(f64, f64, f64)>,
        alpha: f64,
        clip_y1: Option<f64>,
    ) {
        let s = self.size;
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let r = radius.min(0.5 * (x1 - x0)).min(0.5 * (y1 - y0));
        let hw = 0.5 * (x1 - x0) - r;
        let hh = 0.5 * (y1 - y0) - r;
        let ix0 = (x0 - 1.5).floor().max(0.0) as usize;
        let iy0 = (y0 - 1.5).floor().max(0.0) as usize;
        let ix1 = ((x1 + 1.5).ceil().max(0.0) as usize).min(s);
        let eff_y1 = clip_y1.map_or(y1, |cy1| y1.min(cy1));
        let iy1 = ((eff_y1 + 1.5).ceil().max(0.0) as usize).min(s);
        let (tr, tg, tb) = top_color;
        let (br, bg, bb) = bot_color.unwrap_or(top_color);
        let inv_h = 1.0 / (y1 - y0).max(1.0);
        let buf = &mut self.buf;
        for y in iy0..iy1 {
            let py = y as f64 + 0.5;
            let clip_a = clip_y1.map_or(1.0, |cy1| clamp01(cy1 - py + 0.5));
            if clip_a <= 0.0 {
                continue;
            }
            let vt = clamp01((py - y0) * inv_h);
            let cr = tr + (br - tr) * vt;
            let cg = tg + (bg - tg) * vt;
            let cb = tb + (bb - tb) * vt;
            let dy = (py - cy).abs() - hh;
            let oy = dy.max(0.0);
            let oy2 = oy * oy;
            let row = y * s * 4;
            for x in ix0..ix1 {
                let dx = ((x as f64 + 0.5) - cx).abs() - hw;
                let d = if dx <= 0.0 && dy <= 0.0 {
                    dx.max(dy) - r
                } else {
                    let ox = dx.max(0.0);
                    (ox * ox + oy2).sqrt() - r
                };
                let cov = (0.5 - d).min(1.0);
                if cov <= 0.0 {
                    continue;
                }
                let a = cov * alpha * clip_a;
                let idx = row + x * 4;
                if a >= 0.999 {
                    buf[idx] = round_u8(cr);
                    buf[idx + 1] = round_u8(cg);
                    buf[idx + 2] = round_u8(cb);
                } else {
                    let ia = 1.0 - a;
                    buf[idx] = round_u8(f64::from(buf[idx]) * ia + cr * a);
                    buf[idx + 1] = round_u8(f64::from(buf[idx + 1]) * ia + cg * a);
                    buf[idx + 2] = round_u8(f64::from(buf[idx + 2]) * ia + cb * a);
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "procedural icon geometry helper takes explicit bounds, width, and gradient"
    )]
    fn stroke_rrect(
        &mut self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        radius: f64,
        width: f64,
        color_tl: (f64, f64, f64),
        color_br: Option<(f64, f64, f64)>,
        alpha: f64,
    ) {
        let s = self.size;
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let r = radius.min(0.5 * (x1 - x0)).min(0.5 * (y1 - y0));
        let hw = 0.5 * (x1 - x0) - r;
        let hh = 0.5 * (y1 - y0) - r;
        let half_w = 0.5 * width;
        let pad = half_w + 2.0;
        let ix0 = (x0 - pad).floor().max(0.0) as usize;
        let iy0 = (y0 - pad).floor().max(0.0) as usize;
        let ix1 = ((x1 + pad).ceil().max(0.0) as usize).min(s);
        let iy1 = ((y1 + pad).ceil().max(0.0) as usize).min(s);
        let (c0r, c0g, c0b) = color_tl;
        let (c1r, c1g, c1b) = color_br.unwrap_or(color_tl);
        let inv_span = 1.0 / ((x1 - x0) + (y1 - y0)).max(1.0);
        let buf = &mut self.buf;
        for y in iy0..iy1 {
            let py = y as f64 + 0.5;
            let dy = (py - cy).abs() - hh;
            let oy = dy.max(0.0);
            let oy2 = oy * oy;
            let row = y * s * 4;
            for x in ix0..ix1 {
                let px = x as f64 + 0.5;
                let dx = (px - cx).abs() - hw;
                let d = if dx <= 0.0 && dy <= 0.0 {
                    dx.max(dy) - r
                } else {
                    let ox = dx.max(0.0);
                    (ox * ox + oy2).sqrt() - r
                };
                let sd = d.abs() - half_w;
                let cov = (0.5 - sd).min(1.0);
                if cov <= 0.0 {
                    continue;
                }
                let a = cov * alpha;
                let gt = clamp01(((px - x0) + (py - y0)) * inv_span);
                let cr = c0r + (c1r - c0r) * gt;
                let cg = c0g + (c1g - c0g) * gt;
                let cb = c0b + (c1b - c0b) * gt;
                let idx = row + x * 4;
                let ia = 1.0 - a;
                buf[idx] = round_u8(f64::from(buf[idx]) * ia + cr * a);
                buf[idx + 1] = round_u8(f64::from(buf[idx + 1]) * ia + cg * a);
                buf[idx + 2] = round_u8(f64::from(buf[idx + 2]) * ia + cb * a);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "procedural icon geometry helper takes explicit endpoints, radius, and color"
    )]
    fn draw_capsule(
        &mut self,
        ax: f64,
        ay: f64,
        bx: f64,
        by: f64,
        radius: f64,
        color: (f64, f64, f64),
        alpha: f64,
    ) {
        let s = self.size;
        let pad = radius + 2.0;
        let ix0 = (ax.min(bx) - pad).floor().max(0.0) as usize;
        let iy0 = (ay.min(by) - pad).floor().max(0.0) as usize;
        let ix1 = ((ax.max(bx) + pad).ceil().max(0.0) as usize).min(s);
        let iy1 = ((ay.max(by) + pad).ceil().max(0.0) as usize).min(s);
        let vx = bx - ax;
        let vy = by - ay;
        let len2 = (vx * vx + vy * vy).max(1e-6);
        let (cr, cg, cb) = color;
        let buf = &mut self.buf;
        for y in iy0..iy1 {
            let py = y as f64 + 0.5;
            let row = y * s * 4;
            for x in ix0..ix1 {
                let px = x as f64 + 0.5;
                let t = clamp01(((px - ax) * vx + (py - ay) * vy) / len2);
                let dx = px - (ax + t * vx);
                let dy = py - (ay + t * vy);
                let d = (dx * dx + dy * dy).sqrt() - radius;
                let cov = (0.5 - d).min(1.0);
                if cov <= 0.0 {
                    continue;
                }
                let a = cov * alpha;
                let idx = row + x * 4;
                let ia = 1.0 - a;
                buf[idx] = round_u8(f64::from(buf[idx]) * ia + cr * a);
                buf[idx + 1] = round_u8(f64::from(buf[idx + 1]) * ia + cg * a);
                buf[idx + 2] = round_u8(f64::from(buf[idx + 2]) * ia + cb * a);
            }
        }
    }
}

/// Render the Glyph3D Stage macOS squircle icon at `size x size` RGBA8.
pub(crate) fn render_stage_icon(size: u32) -> Vec<u8> {
    let size_u = size as usize;
    let size_f = f64::from(size);
    let cx = size_f * 0.5;
    let cy = size_f * 0.5;
    let half = size_f * (412.0 / 1024.0);
    let sq_r = size_f * (185.0 / 1024.0);
    let bx0 = cx - half;
    let by0 = cy - half;
    let bw = 2.0 * half;
    let bh = 2.0 * half;

    let ux = |u: f64| bx0 + u * bw;
    let vy = |v: f64| by0 + v * bh;
    let sc = |k: f64| k * bw;

    let mut canvas = Canvas::new(size_u);

    // 1. Dark slate interior background + subtle luminous center glow + 3D stage horizon grid.
    let gx_center = ux(0.50);
    let gy_center = vy(0.45);
    let glow_r = sc(0.62);
    let inv_glow_r2 = 1.0 / (glow_r * glow_r);
    let horizon_y = vy(0.73);
    let floor_h = (by0 + bh - horizon_y).max(1.0);
    let iy0 = (by0 - 2.0).floor().max(0.0) as usize;
    let iy1 = ((by0 + bh + 2.0).ceil().max(0.0) as usize).min(size_u);
    let ix0 = (bx0 - 2.0).floor().max(0.0) as usize;
    let ix1 = ((bx0 + bw + 2.0).ceil().max(0.0) as usize).min(size_u);
    let inv_bh = 1.0 / bh.max(1.0);
    let vp_y = vy(0.56);

    for y in iy0..iy1 {
        let py = y as f64 + 0.5;
        let vt = clamp01((py - by0) * inv_bh);
        let base_r = 21.0 + (9.0 - 21.0) * vt;
        let base_g = 27.0 + (12.0 - 27.0) * vt;
        let base_b = 41.0 + (20.0 - 41.0) * vt;
        let dy_g = py - gy_center;
        let dy_g2 = dy_g * dy_g;

        let mut hgrid = 0.0;
        let in_floor = py > horizon_y;
        let mut ray_scale = 0.0;
        if in_floor {
            let ft = (py - horizon_y) / floor_h;
            let z_coord = 2.2 / (ft + 0.28);
            let frac = (z_coord - z_coord.round_ties_even()).abs();
            let line_w = 0.045 / (ft + 0.25);
            if frac < line_w {
                hgrid = (1.0 - frac / line_w) * 0.14 * clamp01(ft * 2.5);
            }
            ray_scale = (py - vp_y) / sc(0.28).max(1.0);
        }

        let row = y * size_u * 4;
        for x in ix0..ix1 {
            let px = x as f64 + 0.5;
            let dx_g = px - gx_center;
            let dist2 = (dx_g * dx_g + dy_g2) * inv_glow_r2;
            let glow = if dist2 < 1.0 {
                let g1 = 1.0 - dist2;
                g1 * g1
            } else {
                0.0
            };

            let mut r = base_r + 16.0 * glow;
            let mut g = base_g + 42.0 * glow;
            let mut b = base_b + 74.0 * glow;

            if in_floor {
                let mut grid_a = hgrid;
                let rx = (px - cx) / (ray_scale * sc(0.18)).max(1.0);
                let rfrac = (rx - rx.round_ties_even()).abs();
                let rthick = 0.028 / ray_scale.max(0.35);
                if rfrac < rthick {
                    let ft = (py - horizon_y) / floor_h;
                    let va = (1.0 - rfrac / rthick) * 0.13 * clamp01(ft * 2.2);
                    if va > grid_a {
                        grid_a = va;
                    }
                }
                if grid_a > 0.0 {
                    r += (64.0 - r) * grid_a;
                    g += (184.0 - g) * grid_a;
                    b += (255.0 - b) * grid_a;
                }
            }

            let idx = row + x * 4;
            canvas.buf[idx] = round_u8(r);
            canvas.buf[idx + 1] = round_u8(g);
            canvas.buf[idx + 2] = round_u8(b);
            canvas.buf[idx + 3] = 255;
        }
    }

    // 2. Left peeking tiled window.
    let (lx0, ly0, lx1, ly1) = (ux(0.058), vy(0.225), ux(0.246), vy(0.745));
    let lr = sc(0.032);
    let l_tb = ly0 + sc(0.068);
    canvas.fill_rrect(
        lx0,
        ly0,
        lx1,
        ly1,
        lr,
        (17.0, 22.0, 34.0),
        Some((13.0, 17.0, 26.0)),
        1.0,
        None,
    );
    canvas.fill_rrect(
        lx0,
        ly0,
        lx1,
        ly1,
        lr,
        (24.0, 32.0, 49.0),
        None,
        1.0,
        Some(l_tb),
    );
    canvas.stroke_rrect(
        lx0,
        ly0,
        lx1,
        ly1,
        lr,
        sc(0.008),
        (52.0, 68.0, 96.0),
        Some((40.0, 52.0, 74.0)),
        1.0,
    );
    canvas.fill_rrect(
        ux(0.092),
        vy(0.249),
        ux(0.184),
        vy(0.268),
        sc(0.009),
        (66.0, 88.0, 124.0),
        None,
        1.0,
        None,
    );
    for (v_bar, u_end, col) in [
        (0.355, 0.206, (64.0, 84.0, 118.0)),
        (0.425, 0.178, (54.0, 72.0, 102.0)),
        (0.495, 0.214, (68.0, 96.0, 134.0)),
        (0.565, 0.162, (50.0, 66.0, 94.0)),
        (0.635, 0.194, (58.0, 76.0, 108.0)),
    ] {
        canvas.fill_rrect(
            ux(0.092),
            vy(v_bar),
            ux(u_end),
            vy(v_bar + 0.024),
            sc(0.010),
            col,
            None,
            1.0,
            None,
        );
    }

    // 3. Right stacked column (top-right and bottom-right windows).
    let (rx0, rx1) = (ux(0.754), ux(0.942));
    let rr = sc(0.032);
    let (rt0, rt1) = (vy(0.215), vy(0.468));
    let rt_tb = rt0 + sc(0.062);
    canvas.fill_rrect(
        rx0,
        rt0,
        rx1,
        rt1,
        rr,
        (18.0, 24.0, 38.0),
        Some((13.0, 18.0, 29.0)),
        1.0,
        None,
    );
    canvas.fill_rrect(
        rx0,
        rt0,
        rx1,
        rt1,
        rr,
        (25.0, 36.0, 56.0),
        None,
        1.0,
        Some(rt_tb),
    );
    canvas.stroke_rrect(
        rx0,
        rt0,
        rx1,
        rt1,
        rr,
        sc(0.008),
        (58.0, 84.0, 120.0),
        Some((42.0, 58.0, 84.0)),
        1.0,
    );
    canvas.fill_rrect(
        ux(0.784),
        vy(0.237),
        ux(0.870),
        vy(0.255),
        sc(0.009),
        (74.0, 118.0, 166.0),
        None,
        1.0,
        None,
    );
    canvas.fill_rrect(
        ux(0.784),
        vy(0.320),
        ux(0.902),
        vy(0.344),
        sc(0.010),
        (76.0, 178.0, 206.0),
        None,
        1.0,
        None,
    );
    canvas.fill_rrect(
        ux(0.784),
        vy(0.376),
        ux(0.872),
        vy(0.400),
        sc(0.010),
        (88.0, 134.0, 198.0),
        None,
        1.0,
        None,
    );

    let (rb0, rb1) = (vy(0.506), vy(0.755));
    let rb_tb = rb0 + sc(0.062);
    canvas.fill_rrect(
        rx0,
        rb0,
        rx1,
        rb1,
        rr,
        (18.0, 24.0, 38.0),
        Some((13.0, 18.0, 29.0)),
        1.0,
        None,
    );
    canvas.fill_rrect(
        rx0,
        rb0,
        rx1,
        rb1,
        rr,
        (25.0, 36.0, 56.0),
        None,
        1.0,
        Some(rb_tb),
    );
    canvas.stroke_rrect(
        rx0,
        rb0,
        rx1,
        rb1,
        rr,
        sc(0.008),
        (58.0, 84.0, 120.0),
        Some((42.0, 58.0, 84.0)),
        1.0,
    );
    canvas.fill_rrect(
        ux(0.784),
        vy(0.528),
        ux(0.862),
        vy(0.546),
        sc(0.009),
        (74.0, 118.0, 166.0),
        None,
        1.0,
        None,
    );
    canvas.fill_rrect(
        ux(0.784),
        vy(0.610),
        ux(0.886),
        vy(0.634),
        sc(0.010),
        (112.0, 154.0, 224.0),
        None,
        1.0,
        None,
    );
    canvas.fill_rrect(
        ux(0.784),
        vy(0.666),
        ux(0.910),
        vy(0.690),
        sc(0.010),
        (96.0, 184.0, 152.0),
        None,
        1.0,
        None,
    );

    // 4. Center hero focused Stage window.
    let (fx0, fy0, fx1, fy1) = (ux(0.284), vy(0.165), ux(0.716), vy(0.782));
    let fr = sc(0.044);
    let f_tb = fy0 + sc(0.088);
    canvas.add_glow_rect(
        fx0,
        fy0,
        fx1,
        fy1,
        fr,
        sc(0.070),
        (56.0, 206.0, 255.0),
        0.42,
    );
    canvas.fill_rrect(
        fx0,
        fy0,
        fx1,
        fy1,
        fr,
        (15.0, 21.0, 34.0),
        Some((10.0, 14.0, 23.0)),
        1.0,
        None,
    );
    canvas.fill_rrect(
        fx0,
        fy0,
        fx1,
        fy1,
        fr,
        (23.0, 37.0, 60.0),
        Some((18.0, 29.0, 48.0)),
        1.0,
        Some(f_tb),
    );
    canvas.fill_rrect(
        fx0 + sc(0.008),
        f_tb - sc(0.004),
        fx1 - sc(0.008),
        f_tb + sc(0.004),
        0.0,
        (44.0, 88.0, 136.0),
        None,
        1.0,
        None,
    );
    canvas.fill_rrect(
        ux(0.324),
        vy(0.197),
        ux(0.476),
        vy(0.221),
        sc(0.012),
        (82.0, 212.0, 255.0),
        None,
        1.0,
        None,
    );
    canvas.fill_rrect(
        ux(0.644),
        vy(0.200),
        ux(0.676),
        vy(0.218),
        sc(0.009),
        (86.0, 120.0, 162.0),
        None,
        1.0,
        None,
    );

    let chev_r = sc(0.0165);
    let chev_x0 = ux(0.342);
    let chev_xm = ux(0.411);
    let chev_yc = vy(0.398);
    let chev_dy = sc(0.056);
    canvas.draw_capsule(
        chev_x0,
        chev_yc - chev_dy,
        chev_xm,
        chev_yc,
        chev_r,
        (74.0, 226.0, 255.0),
        1.0,
    );
    canvas.draw_capsule(
        chev_x0,
        chev_yc + chev_dy,
        chev_xm,
        chev_yc,
        chev_r,
        (74.0, 226.0, 255.0),
        1.0,
    );

    canvas.fill_rrect(
        ux(0.451),
        vy(0.382),
        ux(0.578),
        vy(0.415),
        sc(0.014),
        (232.0, 240.0, 250.0),
        None,
        1.0,
        None,
    );
    let (cur_x0, cur_y0, cur_x1, cur_y1) = (ux(0.598), vy(0.354), ux(0.654), vy(0.443));
    canvas.add_glow_rect(
        cur_x0,
        cur_y0,
        cur_x1,
        cur_y1,
        sc(0.012),
        sc(0.036),
        (62.0, 224.0, 255.0),
        0.45,
    );
    canvas.fill_rrect(
        cur_x0,
        cur_y0,
        cur_x1,
        cur_y1,
        sc(0.012),
        (92.0, 232.0, 255.0),
        Some((54.0, 186.0, 255.0)),
        1.0,
        None,
    );

    for (u0, v0, u1, v1, col) in [
        (0.336, 0.515, 0.474, 0.547, (240.0, 198.0, 116.0)),
        (0.496, 0.515, 0.654, 0.547, (108.0, 182.0, 255.0)),
        (0.336, 0.584, 0.542, 0.616, (92.0, 218.0, 196.0)),
        (0.564, 0.584, 0.636, 0.616, (92.0, 116.0, 154.0)),
        (0.336, 0.653, 0.448, 0.685, (102.0, 168.0, 246.0)),
        (0.470, 0.653, 0.596, 0.685, (82.0, 108.0, 146.0)),
    ] {
        canvas.fill_rrect(
            ux(u0),
            vy(v0),
            ux(u1),
            vy(v1),
            sc(0.014),
            col,
            None,
            1.0,
            None,
        );
    }

    canvas.stroke_rrect(
        fx0,
        fy0,
        fx1,
        fy1,
        fr,
        sc(0.015),
        (92.0, 232.0, 255.0),
        Some((74.0, 152.0, 255.0)),
        1.0,
    );

    // 5. Bottom floating strip/minimap indicator pill.
    let (mx0, my0, mx1, my1) = (ux(0.305), vy(0.842), ux(0.695), vy(0.908));
    let mr = sc(0.032);
    canvas.fill_rrect(
        mx0,
        my0,
        mx1,
        my1,
        mr,
        (17.0, 25.0, 41.0),
        Some((13.0, 19.0, 32.0)),
        1.0,
        None,
    );
    canvas.stroke_rrect(
        mx0,
        my0,
        mx1,
        my1,
        mr,
        sc(0.007),
        (52.0, 86.0, 128.0),
        Some((42.0, 68.0, 104.0)),
        1.0,
    );
    canvas.fill_rrect(
        ux(0.338),
        vy(0.862),
        ux(0.408),
        vy(0.888),
        sc(0.011),
        (66.0, 92.0, 130.0),
        None,
        1.0,
        None,
    );
    canvas.fill_rrect(
        ux(0.428),
        vy(0.858),
        ux(0.572),
        vy(0.892),
        sc(0.014),
        (78.0, 224.0, 255.0),
        Some((66.0, 166.0, 255.0)),
        1.0,
        None,
    );
    canvas.fill_rrect(
        ux(0.592),
        vy(0.862),
        ux(0.662),
        vy(0.888),
        sc(0.011),
        (66.0, 92.0, 130.0),
        None,
        1.0,
        None,
    );

    // 6. Final macOS squircle mask + glowing cyan/blue outer rim + soft drop shadow.
    let mut out = vec![0u8; size_u * size_u * 4];
    let sq_hw = half - sq_r;
    let rim_w = (size_f * (12.0 / 1024.0)).max(2.5);
    let inner_glow_w = (size_f * (36.0 / 1024.0)).max(6.0);
    let shadow_dy = size_f * (14.0 / 1024.0);
    let shadow_blur = (size_f * (22.0 / 1024.0)).max(3.0);
    let inv_rim_w = 1.0 / rim_w;
    let inv_glow_w = 1.0 / inner_glow_w;
    let inv_shadow_blur = 1.0 / shadow_blur;
    let inv_diag = 1.0 / (bw + bh).max(1.0);

    let sy0 = (by0 - 4.0).floor().max(0.0) as usize;
    let sy1 = ((by0 + bh + shadow_dy + shadow_blur + 4.0).ceil().max(0.0) as usize).min(size_u);
    let sx0 = (bx0 - shadow_blur - 4.0).floor().max(0.0) as usize;
    let sx1 = ((bx0 + bw + shadow_blur + 4.0).ceil().max(0.0) as usize).min(size_u);

    for y in sy0..sy1 {
        let py = y as f64 + 0.5;
        let dy = (py - cy).abs() - sq_hw;
        let oy = dy.max(0.0);
        let oy2 = oy * oy;

        let sdy = ((py - shadow_dy) - cy).abs() - sq_hw;
        let soy = sdy.max(0.0);
        let soy2 = soy * soy;

        let row = y * size_u * 4;
        for x in sx0..sx1 {
            let px = x as f64 + 0.5;
            let dx = (px - cx).abs() - sq_hw;
            let d = if dx <= 0.0 && dy <= 0.0 {
                dx.max(dy) - sq_r
            } else {
                let ox = dx.max(0.0);
                (ox * ox + oy2).sqrt() - sq_r
            };

            let body_a = clamp01(0.5 - d);
            let mut shadow_a = 0.0;
            if body_a < 1.0 {
                let sd = if dx <= 0.0 && sdy <= 0.0 {
                    dx.max(sdy) - sq_r
                } else {
                    let sox = dx.max(0.0);
                    (sox * sox + soy2).sqrt() - sq_r
                };
                if sd < shadow_blur {
                    let st = clamp01(1.0 - sd.max(0.0) * inv_shadow_blur);
                    shadow_a = 0.42 * st * st;
                }
            }

            if body_a <= 0.0 && shadow_a <= 0.0 {
                continue;
            }

            let idx = row + x * 4;
            if body_a <= 0.0 {
                out[idx] = 2;
                out[idx + 1] = 6;
                out[idx + 2] = 14;
                out[idx + 3] = round_u8(shadow_a * 255.0);
                continue;
            }

            let mut br = f64::from(canvas.buf[idx]);
            let mut bg = f64::from(canvas.buf[idx + 1]);
            let mut bb = f64::from(canvas.buf[idx + 2]);

            let depth = if d < 0.0 { -d } else { 0.0 };
            if depth < inner_glow_w {
                let gt = clamp01(((px - bx0) + (py - by0)) * inv_diag);
                let rim_r = 60.0 + (74.0 - 60.0) * gt;
                let rim_g = 228.0 + (148.0 - 228.0) * gt;
                let rim_b = 255.0;

                let g_t = 1.0 - depth * inv_glow_w;
                let g_mix = 0.24 * g_t * g_t;
                br += (rim_r - br) * g_mix;
                bg += (rim_g - bg) * g_mix;
                bb += (rim_b - bb) * g_mix;

                if depth < rim_w {
                    let r_t = 1.0 - depth * inv_rim_w;
                    let r_mix = 0.88 * (r_t * r_t * (3.0 - 2.0 * r_t));
                    let top_hi = clamp01(1.0 - (py - by0) / (bh * 0.28)) * 0.18 * r_t;
                    br = br * (1.0 - r_mix) + rim_r * r_mix + (255.0 - br) * top_hi;
                    bg = bg * (1.0 - r_mix) + rim_g * r_mix + (255.0 - bg) * top_hi;
                    bb = bb * (1.0 - r_mix) + rim_b * r_mix + (255.0 - bb) * top_hi;
                }
            }

            if body_a >= 0.999 {
                out[idx] = round_u8(br);
                out[idx + 1] = round_u8(bg);
                out[idx + 2] = round_u8(bb);
                out[idx + 3] = 255;
            } else {
                let out_a = body_a + shadow_a * (1.0 - body_a);
                let inv_out_a = 1.0 / out_a;
                let s_w = shadow_a * (1.0 - body_a);
                out[idx] = round_u8((br * body_a + 2.0 * s_w) * inv_out_a);
                out[idx + 1] = round_u8((bg * body_a + 6.0 * s_w) * inv_out_a);
                out[idx + 2] = round_u8((bb * body_a + 14.0 * s_w) * inv_out_a);
                out[idx + 3] = round_u8(out_a * 255.0);
            }
        }
    }

    out
}

/// Generate the procedural Stage icon PNG at `size x size` and write it to `out`.
pub(crate) fn write_stage_icon(out: &Path, size: u32) -> Result<(), String> {
    if !(16..=4096).contains(&size) {
        return Err(format!("stage icon size {size} out of range 16..=4096"));
    }
    let rgba = render_stage_icon(size);
    write_rgba_png(out, size, size, &rgba)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    /// Pure-Rust `render_stage_icon` writes a valid RGBA8 PNG with transparent corners, opaque
    /// squircle center, and deterministic pixel hash matching the retired Python generator.
    #[test]
    fn procedural_stage_icon_renders_valid_deterministic_png() {
        let rgba = render_stage_icon(128);
        assert_eq!(rgba.len(), 128 * 128 * 4);
        // Top-left corner outside squircle is transparent; center inside hero window is opaque.
        assert_eq!(rgba[3], 0, "corner pixel must be transparent");
        let mid = (64 * 128 + 64) * 4;
        assert_eq!(rgba[mid + 3], 255, "center pixel must be opaque");

        let tmp = std::env::temp_dir().join(format!("glyph-stage-icon-{}.png", std::process::id()));
        write_stage_icon(&tmp, 128).expect("write PNG");
        let file = File::open(&tmp).unwrap();
        let mut reader = png::Decoder::new(std::io::BufReader::new(file))
            .read_info()
            .unwrap();
        let mut decoded = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut decoded).unwrap();
        assert_eq!((info.width, info.height), (128, 128));
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(&decoded[..rgba.len()], rgba.as_slice());
        let _ = fs::remove_file(&tmp);

        // Pinned RGBA8 SHA-256 verified byte-identical to retired `tools/gen_stage_icon.py` (D4).
        let digest = Sha256::digest(&rgba);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex, "f1274bb16319e44de3cf8314a5fb950558d1a13b12b70b4cd2d50a48d24a0cad",
            "128x128 stage icon RGBA8 pixels drifted from pinned reference"
        );
    }

    #[test]
    fn write_stage_icon_rejects_out_of_range_sizes() {
        let p = std::env::temp_dir().join("glyph-stage-icon-bad.png");
        assert!(write_stage_icon(&p, 8).is_err());
        assert!(write_stage_icon(&p, 8192).is_err());
    }
}
