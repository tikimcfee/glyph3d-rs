//! CPU-only unit tests for colour conversion, glyph quantization, and banded Slug encoding.

use super::super::render::clear_color;
use crate::batch::{pack_rgba, quantize_glyph_px, unpack_rgba};

#[test]
fn unpack_inverts_pack() {
    let c = [0.2, 0.4, 0.6, 1.0];
    let u = unpack_rgba(pack_rgba(c));
    for i in 0..4 {
        assert!((u[i] - c[i]).abs() < 1.0 / 255.0);
    }
}

#[test]
fn clear_colour_decodes_srgb_only_for_srgb_targets() {
    let lin = clear_color([0.5, 0.5, 0.5, 1.0], true);
    assert!((lin.r - 0.214_041).abs() < 1e-5, "{}", lin.r);
    let raw = clear_color([0.5, 0.5, 0.5, 1.0], false);
    assert!((raw.r - 0.5).abs() < 1e-9);
}

#[test]
fn quantize_glyph_px_matches_wgsl_round_ties_even() {
    assert_eq!(quantize_glyph_px(1.0, 1.0, 14.5, 15.5, 1.0), Some((14, 16)));
    assert_eq!(quantize_glyph_px(2.0, 1.0, 8.0, 16.0, 2.0), Some((32, 32)));
    assert_eq!(quantize_glyph_px(0.2, 0.2, 1.0, 1.0, 1.0), Some((1, 1)));
    assert_eq!(quantize_glyph_px(0.0, 1.0, 10.0, 20.0, 1.0), None);
    assert_eq!(quantize_glyph_px(1.0, f32::NAN, 10.0, 20.0, 1.0), None);
}

#[test]
fn banded_slug_encoder_packs_tight_bbox_and_descending_bands() {
    let q = |v: f32| (v * 65535.0).round() as u32;
    let raw_curves = vec![
        q(0.1),
        q(0.2),
        q(0.3),
        q(0.4),
        q(0.5),
        q(0.6),
        0,
        0,
        q(0.4),
        q(0.3),
        q(0.7),
        q(0.5),
        q(0.9),
        q(0.8),
        0,
        0,
    ];
    let (bbox, words) = glyph_font::encode_banded_glyph_texels(&raw_curves, 0, 2, false);
    let bx0 = (bbox & 0xFF) as f32 / 255.0;
    let by0 = ((bbox >> 8) & 0xFF) as f32 / 255.0;
    let bx1 = ((bbox >> 16) & 0xFF) as f32 / 255.0;
    let by1 = ((bbox >> 24) & 0xFF) as f32 / 255.0;
    assert!(bx0 <= 0.11 && by0 <= 0.21 && bx1 >= 0.89 && by1 >= 0.79);
    assert!(words.len() >= 8 && words.len() % 4 == 0);
    for b in 0..4 {
        let hdr = words[b];
        let start = (hdr & 0xFFFF) as usize;
        let count = (hdr >> 16) as usize;
        let mut prev_max_x = u32::MAX;
        for i in 0..count {
            let t = (2 + start + i) * 4;
            let max_x = words[t + 3] & 0xFFFF;
            assert!(
                max_x <= prev_max_x,
                "H-band {b} not descending: {max_x} > {prev_max_x}"
            );
            prev_max_x = max_x;
        }
    }
    for b in 0..4 {
        let hdr = words[4 + b];
        let start = (hdr & 0xFFFF) as usize;
        let count = (hdr >> 16) as usize;
        let mut prev_max_y = u32::MAX;
        for i in 0..count {
            let t = (2 + start + i) * 4;
            let max_y = words[t + 3] >> 16;
            assert!(
                max_y <= prev_max_y,
                "V-band {b} not descending: {max_y} > {prev_max_y}"
            );
            prev_max_y = max_y;
        }
    }
    let (sprite_bbox, _) = glyph_font::encode_banded_glyph_texels(&raw_curves, 0, 2, true);
    assert_eq!(sprite_bbox, 0xFFFF_0000);
}

#[test]
fn banded_slug_coverage_matches_unbanded_oracle() {
    type V = (f32, f32);
    fn rot90(v: V) -> V {
        (v.1, -v.0)
    }
    fn compute_coverage(lo: f32, inv_w: f32, p0: V, p1: V, p2: V) -> f32 {
        let all_above = p0.1 > 0.0 && p1.1 > 0.0 && p2.1 > 0.0;
        let all_below = p0.1 < 0.0 && p1.1 < 0.0 && p2.1 < 0.0;
        let all_left = p0.0 <= lo && p1.0 <= lo && p2.0 <= lo;
        if all_above || all_below || all_left {
            return 0.0;
        }
        let a = (p0.0 - 2.0 * p1.0 + p2.0, p0.1 - 2.0 * p1.1 + p2.1);
        let b = (p0.0 - p1.0, p0.1 - p1.1);
        let c = p0;
        let (mut t0, mut t1, mut ok) = (-1.0f32, -1.0f32, true);
        if a.1.abs() >= 1e-5 {
            let r = b.1 * b.1 - a.1 * c.1;
            if r > 0.0 {
                let s = r.sqrt();
                let q = b.1 + if b.1 >= 0.0 { s } else { -s };
                if b.1 >= 0.0 {
                    t0 = c.1 / q;
                    t1 = q / a.1;
                } else {
                    t0 = q / a.1;
                    t1 = c.1 / q;
                }
            } else {
                ok = false;
            }
        } else {
            let d = p0.1 - p2.1;
            if d.abs() >= 1e-6 {
                let t = p0.1 / d;
                if p0.1 < p2.1 {
                    t1 = t;
                } else {
                    t0 = t;
                }
            } else {
                ok = false;
            }
        }
        let mut res = 0.0;
        if ok {
            if (0.0..1.0).contains(&t0) {
                let x = (a.0 * t0 - 2.0 * b.0) * t0 + c.0;
                res += ((x - lo) * inv_w).clamp(0.0, 1.0);
            }
            if (0.0..1.0).contains(&t1) {
                let x = (a.0 * t1 - 2.0 * b.0) * t1 + c.0;
                res -= ((x - lo) * inv_w).clamp(0.0, 1.0);
            }
        }
        res
    }
    fn pixel_box(at0: V, fw: V, sprite: bool) -> (V, V, V, V, V) {
        let mut at = at0;
        let mut lo = (at.0 - 0.5 * fw.0, at.1 - 0.5 * fw.1);
        let mut hi = (at.0 + 0.5 * fw.0, at.1 + 0.5 * fw.1);
        if sprite {
            lo = (lo.0.max(0.0), lo.1.max(0.0));
            hi = (hi.0.min(1.0), hi.1.min(1.0));
            at = (at.0.clamp(1e-4, 1.0 - 1e-4), at.1.clamp(1e-4, 1.0 - 1e-4));
        }
        let inv_w = (1.0 / (hi.0 - lo.0).max(1e-6), 1.0 / (hi.1 - lo.1).max(1e-6));
        (at, (lo.0 - at.0, lo.1 - at.1), inv_w, lo, hi)
    }
    fn eval_unbanded(raw: &[u32], start: u32, count: u32, at0: V, fw: V, sprite: bool) -> f32 {
        let (at, lo, inv_w, _, _) = pixel_box(at0, fw, sprite);
        let mut cov = 0.0;
        for i in 0..count.min(512) {
            let b = ((start + i) * 8) as usize;
            let g = |k: usize| raw[b + k] as f32 / 65535.0;
            let p0 = (g(0) - at.0, g(1) - at.1);
            let p1 = (g(2) - at.0, g(3) - at.1);
            let p2 = (g(4) - at.0, g(5) - at.1);
            cov += compute_coverage(lo.0, inv_w.0, p0, p1, p2);
            cov += compute_coverage(lo.1, inv_w.1, rot90(p0), rot90(p1), rot90(p2));
        }
        (cov.abs() * 0.5).clamp(0.0, 1.0)
    }
    fn eval_banded(words: &[u32], bbox: u32, at0: V, fw: V, sprite: bool) -> f32 {
        let (at, lo, inv_w, lo_abs, hi) = pixel_box(at0, fw, sprite);
        let bb = if sprite { 0xFFFF_0000 } else { bbox };
        let bx0 = (bb & 0xFF) as f32 / 255.0;
        let by0 = ((bb >> 8) & 0xFF) as f32 / 255.0;
        let bx1 = ((bb >> 16) & 0xFF) as f32 / 255.0;
        let by1 = ((bb >> 24) & 0xFF) as f32 / 255.0;
        let mut cov = 0.0;
        if hi.0 >= bx0 && lo_abs.0 <= bx1 && hi.1 >= by0 && lo_abs.1 <= by1 {
            let tex = |i: usize| {
                [
                    words[i * 4],
                    words[i * 4 + 1],
                    words[i * 4 + 2],
                    words[i * 4 + 3],
                ]
            };
            let (hh, vh) = (tex(0), tex(1));
            let pt = |w: u32| {
                (
                    (w & 0xFFFF) as f32 / 65535.0 - at.0,
                    (w >> 16) as f32 / 65535.0 - at.1,
                )
            };
            let bh = (by1 - by0).max(1.0 / 255.0);
            let hb = ((at.1 - by0) / bh * 4.0).floor().clamp(0.0, 3.0) as usize;
            let (hs, hn) = ((hh[hb] & 0xFFFF) as usize, (hh[hb] >> 16).min(512) as usize);
            for i in 0..hn {
                let t = tex(2 + hs + i);
                if ((t[3] & 0xFFFF) as f32 / 65535.0) <= lo_abs.0 {
                    break;
                }
                cov += compute_coverage(lo.0, inv_w.0, pt(t[0]), pt(t[1]), pt(t[2]));
            }
            let bw = (bx1 - bx0).max(1.0 / 255.0);
            let vb = ((at.0 - bx0) / bw * 4.0).floor().clamp(0.0, 3.0) as usize;
            let (vs, vn) = ((vh[vb] & 0xFFFF) as usize, (vh[vb] >> 16).min(512) as usize);
            for i in 0..vn {
                let t = tex(2 + vs + i);
                if ((t[3] >> 16) as f32 / 65535.0) <= lo_abs.1 {
                    break;
                }
                cov += compute_coverage(
                    lo.1,
                    inv_w.1,
                    rot90(pt(t[0])),
                    rot90(pt(t[1])),
                    rot90(pt(t[2])),
                );
            }
        }
        (cov.abs() * 0.5).clamp(0.0, 1.0)
    }

    let mut font = crate::fonts::load_stage_font(None).expect("bundled stage font loads");
    let fam = font.family;
    let sample_chars = [
        'A', 'g', 'W', 'M', '@', '#', '_', '0', '8', 'é', 'Ω', '─', '┼', '█', '⣿', '✓',
    ];
    let mut slots = Vec::new();
    for face in [glyph_font::Face::Regular, glyph_font::Face::Bold] {
        for &ch in &sample_chars {
            slots.push((ch, font.atlas.glyph(fam, face, ch)));
        }
    }
    let raw = font.atlas.curve_texture().data.to_vec();
    let footprints: [V; 3] = [(0.25, 0.125), (0.06, 0.03), (0.01, 0.005)];
    let grid = 23usize;
    let mut tested_glyphs = 0usize;
    let mut worst_diff = 0.0f32;
    for &(ch, slot) in &slots {
        let [start, count, mode, _arg] = font.atlas.map_entry(slot);
        if !((mode == 0 || mode == 3) && count > 0) {
            continue;
        }
        tested_glyphs += 1;
        let sprite = mode == 3;
        let (bbox, words) = glyph_font::encode_banded_glyph_texels(&raw, start, count, sprite);
        let bx0 = (bbox & 0xFF) as f32 / 255.0;
        let by0 = ((bbox >> 8) & 0xFF) as f32 / 255.0;
        let bx1 = ((bbox >> 16) & 0xFF) as f32 / 255.0;
        let by1 = ((bbox >> 24) & 0xFF) as f32 / 255.0;
        for &fw in &footprints {
            let pad_x = 0.06f32.max(fw.0);
            let pad_y = 0.06f32.max(fw.1);
            let (u0, u1) = ((bx0 - pad_x).clamp(0.0, 1.0), (bx1 + pad_x).clamp(0.0, 1.0));
            let (v0, v1) = ((by0 - pad_y).clamp(0.0, 1.0), (by1 + pad_y).clamp(0.0, 1.0));
            for iy in 0..grid {
                for ix in 0..grid {
                    let at = (
                        (ix as f32 + 0.37) / grid as f32,
                        (iy as f32 + 0.61) / grid as f32,
                    );
                    let old = eval_unbanded(&raw, start, count, at, fw, sprite);
                    let banded = eval_banded(&words, bbox, at, fw, sprite);
                    let diff = (old - banded).abs();
                    worst_diff = worst_diff.max(diff);
                    assert!(
                        diff < 1e-4,
                        "glyph {ch:?} (sprite={sprite}) fw={fw:?} at={at:?}: old={old} banded={banded} diff={diff}"
                    );
                    if !sprite && (at.0 < u0 || at.0 > u1 || at.1 < v0 || at.1 > v1) {
                        assert!(
                            old < 1.0 / 255.0,
                            "cropped ink on {ch:?} fw={fw:?} at={at:?}: cov={old}"
                        );
                    }
                }
            }
        }
        let fine_fw: V = (0.002, 0.002);
        let bw = (bx1 - bx0).max(1.0 / 255.0);
        let bh = (by1 - by0).max(1.0 / 255.0);
        let deltas = [-2e-3f32, -1e-3, -1e-5, 1e-5, 1e-3, 2e-3];
        let sweep = 23usize;
        for k in 0..=4usize {
            let y_edge = by0 + (k as f32) * 0.25 * bh;
            let x_edge = bx0 + (k as f32) * 0.25 * bw;
            for &d in &deltas {
                let y = (y_edge + d).clamp(1e-5, 1.0 - 1e-5);
                let x = (x_edge + d).clamp(1e-5, 1.0 - 1e-5);
                for s in 0..sweep {
                    let t = (s as f32 + 0.31) / sweep as f32;
                    for at in [(bx0 + t * bw, y), (x, by0 + t * bh)] {
                        let at = (at.0.clamp(1e-5, 1.0 - 1e-5), at.1.clamp(1e-5, 1.0 - 1e-5));
                        let old = eval_unbanded(&raw, start, count, at, fine_fw, sprite);
                        let banded = eval_banded(&words, bbox, at, fine_fw, sprite);
                        let diff = (old - banded).abs();
                        worst_diff = worst_diff.max(diff);
                        assert!(
                            diff < 1e-4,
                            "boundary probe {ch:?} (sprite={sprite}) k={k} d={d} at={at:?}: old={old} banded={banded} diff={diff}"
                        );
                    }
                }
            }
        }
    }
    assert!(
        tested_glyphs >= 20,
        "expected >=20 glyphs, got {tested_glyphs}"
    );
    assert!(worst_diff < 1e-4, "worst_diff={worst_diff}");
}
