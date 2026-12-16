//! 4×4 banded Slug curve encoder and CPU backing buffers shared by `wall-render` and `glyph-compose`.
//!
//! Re-encodes un-banded `FontAtlas` quadratic Bezier curves (2 `RGBA32Uint` texels per curve)
//! into a 1-texel-per-curve (16 B) 4-horizontal / 4-vertical banded layout with tight outward-rounded
//! `u8` bounding boxes and descending `max_x` / `max_y` sort order for fragment early-out:
//!
//! - `glyphmap[slot] = [band_start, curve_count, mode, arg_or_bbox]`
//!   - For outline glyphs (`mode == GLYPH_MODE_OUTLINE`), word 3 packs `[bx0, by0, bx1, by1]` as
//!     conservative outward-rounded `u8` bounds (`bx0 * 257 <= min_u16`, `bx1 * 257 >= max_u16`).
//!   - For cell sprites (`mode == GLYPH_MODE_SPRITE`), word 3 preserves the sprite alpha argument and
//!     the bands span the full `[0, 1]^2` cell domain.
//! - `curves[band_start + 0]`: 4 horizontal band headers `(offset_u16 | (count_u16 << 16))`
//!   relative to `band_start + 2`, sorted descending by `max_x` (purely horizontal curves omitted).
//! - `curves[band_start + 1]`: 4 vertical band headers `(offset_u16 | (count_u16 << 16))`
//!   relative to `band_start + 2`, sorted descending by `max_y` (purely vertical curves omitted).
//! - `curves[band_start + 2 + i]`: 1 texel (4 × `u32`) per band-curve entry:
//!   `[p0x | (p0y << 16), p1x | (p1y << 16), p2x | (p2y << 16), max_x | (max_y << 16)]`.

use std::ops::Range;

use crate::atlas::FontAtlas;
use crate::buffer::{TextureBacking, TextureDirty};
use crate::constants::{
    GLYPH_MODE_OUTLINE, GLYPH_MODE_SPRITE, TEXTURE_WIDTH, U32S_PER_CURVE, U32S_PER_TEXEL,
};

/// Maximum curves encoded per glyph, matching the fragment shaders' `MAX_CURVES` safety bound.
pub const MAX_BANDED_CURVES: u32 = 512;

/// Packed full-cell `[0, 0, 255, 255]` bounding box used for cell sprites and empty outlines.
pub const FULL_CELL_BBOX_U32: u32 = 0xFFFF_0000;

/// Dirty texel spans produced by [`BandedSlugBuffer::sync_slots`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BandedDirty {
    pub curves: TextureDirty,
    pub glyphmap: TextureDirty,
}

impl BandedDirty {
    /// Whether either backing texture needs a GPU upload or reallocation.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.curves.is_dirty() || self.glyphmap.is_dirty()
    }
}

/// CPU-side backing buffers for the 4×4 banded Slug `curves` and `glyphmap` `RGBA32Uint` textures.
///
/// Both `wall-render` and `glyph-compose` sync newly encoded [`FontAtlas`] slots into this buffer
/// and upload only the returned [`BandedDirty`] spans to their own GPU textures.
pub struct BandedSlugBuffer {
    curve_data: Vec<u32>,
    curve_rows: u32,
    curve_texels: u32,
    curve_gen: u64,
    map_data: Vec<u32>,
    map_rows: u32,
    map_gen: u64,
}

impl BandedSlugBuffer {
    /// Allocate zero-initialised banded curve and glyphmap buffers with `curve_rows` and
    /// `map_rows` rows of [`TEXTURE_WIDTH`] `RGBA32Uint` texels (clamped to at least 1 row).
    #[must_use]
    pub fn new(curve_rows: u32, map_rows: u32) -> Self {
        let curve_rows = curve_rows.max(1);
        let map_rows = map_rows.max(1);
        let curve_len =
            (TEXTURE_WIDTH as usize) * (curve_rows as usize) * (U32S_PER_TEXEL as usize);
        let map_len = (TEXTURE_WIDTH as usize) * (map_rows as usize) * (U32S_PER_TEXEL as usize);
        Self {
            curve_data: vec![0u32; curve_len],
            curve_rows,
            curve_texels: 0,
            curve_gen: 0,
            map_data: vec![0u32; map_len],
            map_rows,
            map_gen: 0,
        }
    }

    /// Current banded curves texture backing view (`TEXTURE_WIDTH × curve_rows` `RGBA32Uint`).
    #[must_use]
    pub fn curve_texture(&self) -> TextureBacking<'_> {
        TextureBacking {
            data: &self.curve_data,
            width: TEXTURE_WIDTH,
            height: self.curve_rows,
            generation: self.curve_gen,
        }
    }

    /// Current banded glyphmap texture backing view (`TEXTURE_WIDTH × map_rows` `RGBA32Uint`).
    #[must_use]
    pub fn glyphmap_texture(&self) -> TextureBacking<'_> {
        TextureBacking {
            data: &self.map_data,
            width: TEXTURE_WIDTH,
            height: self.map_rows,
            generation: self.map_gen,
        }
    }

    /// Number of banded curve texels currently allocated in [`Self::curve_texture`].
    #[must_use]
    pub const fn curve_texel_count(&self) -> u32 {
        self.curve_texels
    }

    /// Read the banded glyphmap entry `[band_start, curve_count, mode, arg_or_bbox]` for `slot`,
    /// or `[0; 4]` if `slot` is out of bounds.
    #[must_use]
    pub fn map_entry(&self, slot: u32) -> [u32; 4] {
        let start = (slot as usize) * (U32S_PER_TEXEL as usize);
        if start + 4 <= self.map_data.len() {
            [
                self.map_data[start],
                self.map_data[start + 1],
                self.map_data[start + 2],
                self.map_data[start + 3],
            ]
        } else {
            [0; 4]
        }
    }

    /// Encode `slot_range` from `atlas` into the banded buffers, growing backing rows by powers of
    /// two as needed, and return exact [`BandedDirty`] spans for incremental GPU upload.
    pub fn sync_slots(&mut self, atlas: &FontAtlas, slot_range: Range<u32>) -> BandedDirty {
        if slot_range.is_empty() {
            return BandedDirty {
                curves: TextureDirty {
                    texel_range: None,
                    generation: self.curve_gen,
                    grew: false,
                },
                glyphmap: TextureDirty {
                    texel_range: None,
                    generation: self.map_gen,
                    grew: false,
                },
            };
        }

        let raw_curves = atlas.curve_texture().data;
        let curve_lo = self.curve_texels;
        let mut curve_grew = false;
        let mut map_grew = false;

        let need_map_texels = slot_range.end as usize;
        let cur_map_cap = (TEXTURE_WIDTH as usize) * (self.map_rows as usize);
        if need_map_texels > cur_map_cap {
            let mut next_rows = self.map_rows.max(1);
            while (TEXTURE_WIDTH as usize) * (next_rows as usize) < need_map_texels {
                next_rows *= 2;
            }
            self.map_rows = next_rows;
            self.map_data.resize(
                (TEXTURE_WIDTH as usize) * (next_rows as usize) * (U32S_PER_TEXEL as usize),
                0,
            );
            self.map_gen += 1;
            map_grew = true;
        }

        for slot in slot_range.clone() {
            let entry = atlas.map_entry(slot);
            let [curve_start, curve_count, mode, arg] = entry;
            let mapped = if (mode == GLYPH_MODE_OUTLINE || mode == GLYPH_MODE_SPRITE)
                && curve_count > 0
            {
                let (bbox_u32, texels) = encode_banded_glyph_texels(
                    raw_curves,
                    curve_start,
                    curve_count,
                    mode == GLYPH_MODE_SPRITE,
                );
                let n_texels = (texels.len() / (U32S_PER_TEXEL as usize)) as u32;
                let base_texel = self.curve_texels;
                let end_texel = base_texel + n_texels;
                let cur_curve_cap = TEXTURE_WIDTH * self.curve_rows;
                if end_texel > cur_curve_cap {
                    let mut next_rows = self.curve_rows.max(1);
                    while TEXTURE_WIDTH * next_rows < end_texel {
                        next_rows *= 2;
                    }
                    self.curve_rows = next_rows;
                    self.curve_data.resize(
                        (TEXTURE_WIDTH as usize) * (next_rows as usize) * (U32S_PER_TEXEL as usize),
                        0,
                    );
                    self.curve_gen += 1;
                    curve_grew = true;
                }
                let dst_word = (base_texel as usize) * (U32S_PER_TEXEL as usize);
                self.curve_data[dst_word..dst_word + texels.len()].copy_from_slice(&texels);
                self.curve_texels = end_texel;
                [
                    base_texel,
                    curve_count,
                    mode,
                    if mode == GLYPH_MODE_OUTLINE {
                        bbox_u32
                    } else {
                        arg
                    },
                ]
            } else {
                entry
            };
            let dst = (slot as usize) * (U32S_PER_TEXEL as usize);
            self.map_data[dst..dst + 4].copy_from_slice(&mapped);
        }

        let curve_hi = self.curve_texels;
        BandedDirty {
            curves: TextureDirty {
                texel_range: (curve_hi > curve_lo).then_some(curve_lo..curve_hi),
                generation: self.curve_gen,
                grew: curve_grew,
            },
            glyphmap: TextureDirty {
                texel_range: Some(slot_range),
                generation: self.map_gen,
                grew: map_grew,
            },
        }
    }
}

/// Encode one glyph's un-banded curves (`raw_curves`, [`U32S_PER_CURVE`] `u32` words per curve)
/// into a packed `u8` bounding box `[bx0, by0, bx1, by1]` and flat `RGBA32Uint` texel words
/// (`2` header texels + `4` H-bands + `4` V-bands, 1 texel / 16 B per curve entry).
#[must_use]
pub fn encode_banded_glyph_texels(
    raw_curves: &[u32],
    curve_start: u32,
    curve_count: u32,
    full_cell_domain: bool,
) -> (u32, Vec<u32>) {
    #[derive(Clone, Copy)]
    struct PackedBandCurve {
        p0x: u32,
        p0y: u32,
        p1x: u32,
        p1y: u32,
        p2x: u32,
        p2y: u32,
        min_x: u32,
        max_x: u32,
        min_y: u32,
        max_y: u32,
    }

    let count = curve_count.min(MAX_BANDED_CURVES) as usize;
    let mut curves = Vec::with_capacity(count);
    let mut glyph_min_x = 65535u32;
    let mut glyph_min_y = 65535u32;
    let mut glyph_max_x = 0u32;
    let mut glyph_max_y = 0u32;

    for i in 0..count {
        let base = ((curve_start as usize) + i) * (U32S_PER_CURVE as usize);
        if base + 6 > raw_curves.len() {
            break;
        }
        let p0x = raw_curves[base] & 0xFFFF;
        let p0y = raw_curves[base + 1] & 0xFFFF;
        let p1x = raw_curves[base + 2] & 0xFFFF;
        let p1y = raw_curves[base + 3] & 0xFFFF;
        let p2x = raw_curves[base + 4] & 0xFFFF;
        let p2y = raw_curves[base + 5] & 0xFFFF;
        let min_x = p0x.min(p1x).min(p2x);
        let max_x = p0x.max(p1x).max(p2x);
        let min_y = p0y.min(p1y).min(p2y);
        let max_y = p0y.max(p1y).max(p2y);
        glyph_min_x = glyph_min_x.min(min_x);
        glyph_min_y = glyph_min_y.min(min_y);
        glyph_max_x = glyph_max_x.max(max_x);
        glyph_max_y = glyph_max_y.max(max_y);
        curves.push(PackedBandCurve {
            p0x,
            p0y,
            p1x,
            p1y,
            p2x,
            p2y,
            min_x,
            max_x,
            min_y,
            max_y,
        });
    }

    let (bx0_u8, by0_u8, bx1_u8, by1_u8) = if full_cell_domain || curves.is_empty() {
        (0u32, 0u32, 255u32, 255u32)
    } else {
        // Outward-rounded u8 bbox (`u8 * 257 <= u16` for min, `u8 * 257 >= u16` for max).
        let x0 = (glyph_min_x / 257).min(255);
        let y0 = (glyph_min_y / 257).min(255);
        let x1 = glyph_max_x.div_ceil(257).min(255).max(x0);
        let y1 = glyph_max_y.div_ceil(257).min(255).max(y0);
        (x0, y0, x1, y1)
    };
    let bbox_u32 = bx0_u8 | (by0_u8 << 8) | (bx1_u8 << 16) | (by1_u8 << 24);

    let bx0 = bx0_u8 as f32 / 255.0;
    let by0 = by0_u8 as f32 / 255.0;
    let bx1 = bx1_u8 as f32 / 255.0;
    let by1 = by1_u8 as f32 / 255.0;
    let band_width = (bx1 - bx0).max(1.0 / 255.0);
    let band_height = (by1 - by0).max(1.0 / 255.0);
    const BAND_EPS: f32 = 2e-4;

    let mut h_bands: [Vec<PackedBandCurve>; 4] = Default::default();
    let mut v_bands: [Vec<PackedBandCurve>; 4] = Default::default();

    for &curve in &curves {
        // Purely horizontal curves never cross a horizontal ray; purely vertical never cross vertical.
        if !(curve.p0y == curve.p1y && curve.p1y == curve.p2y) {
            let cy0 = curve.min_y as f32 / 65535.0;
            let cy1 = curve.max_y as f32 / 65535.0;
            for (b, band) in h_bands.iter_mut().enumerate() {
                let lo = if b == 0 {
                    f32::NEG_INFINITY
                } else {
                    by0 + (b as f32) * 0.25 * band_height - BAND_EPS
                };
                let hi = if b == 3 {
                    f32::INFINITY
                } else {
                    by0 + ((b + 1) as f32) * 0.25 * band_height + BAND_EPS
                };
                if cy1 >= lo && cy0 <= hi {
                    band.push(curve);
                }
            }
        }
        if !(curve.p0x == curve.p1x && curve.p1x == curve.p2x) {
            let cx0 = curve.min_x as f32 / 65535.0;
            let cx1 = curve.max_x as f32 / 65535.0;
            for (b, band) in v_bands.iter_mut().enumerate() {
                let lo = if b == 0 {
                    f32::NEG_INFINITY
                } else {
                    bx0 + (b as f32) * 0.25 * band_width - BAND_EPS
                };
                let hi = if b == 3 {
                    f32::INFINITY
                } else {
                    bx0 + ((b + 1) as f32) * 0.25 * band_width + BAND_EPS
                };
                if cx1 >= lo && cx0 <= hi {
                    band.push(curve);
                }
            }
        }
    }

    for band in &mut h_bands {
        band.sort_unstable_by_key(|a| std::cmp::Reverse(a.max_x));
    }
    for band in &mut v_bands {
        band.sort_unstable_by_key(|a| std::cmp::Reverse(a.max_y));
    }

    let total_entries: usize = h_bands.iter().chain(&v_bands).map(Vec::len).sum();
    let mut out = Vec::with_capacity((2 + total_entries) * (U32S_PER_TEXEL as usize));
    let mut h_hdr = [0u32; 4];
    let mut v_hdr = [0u32; 4];
    let mut cursor = 0u32;
    for (i, band) in h_bands.iter().enumerate() {
        let cnt = band.len() as u32;
        h_hdr[i] = (cursor & 0xFFFF) | ((cnt & 0xFFFF) << 16);
        cursor += cnt;
    }
    for (i, band) in v_bands.iter().enumerate() {
        let cnt = band.len() as u32;
        v_hdr[i] = (cursor & 0xFFFF) | ((cnt & 0xFFFF) << 16);
        cursor += cnt;
    }
    out.extend_from_slice(&h_hdr);
    out.extend_from_slice(&v_hdr);
    for band in h_bands.iter().chain(&v_bands) {
        for c in band {
            out.push(c.p0x | (c.p0y << 16));
            out.push(c.p1x | (c.p1y << 16));
            out.push(c.p2x | (c.p2y << 16));
            out.push(c.max_x | (c.max_y << 16));
        }
    }
    (bbox_u32, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quant(v: f32) -> u32 {
        (v.clamp(0.0, 1.0) * 65535.0).round() as u32
    }

    #[test]
    fn banded_encoder_packs_tight_bbox_and_descending_bands() {
        // Two diagonal curves spanning [0.1..0.5] and [0.4..0.9] inside the cell.
        let raw_curves = vec![
            quant(0.1),
            quant(0.2),
            quant(0.3),
            quant(0.4),
            quant(0.5),
            quant(0.6),
            0,
            0,
            quant(0.4),
            quant(0.3),
            quant(0.7),
            quant(0.5),
            quant(0.9),
            quant(0.8),
            0,
            0,
        ];
        let (bbox, words) = encode_banded_glyph_texels(&raw_curves, 0, 2, false);
        let bx0 = (bbox & 0xFF) as f32 / 255.0;
        let by0 = ((bbox >> 8) & 0xFF) as f32 / 255.0;
        let bx1 = ((bbox >> 16) & 0xFF) as f32 / 255.0;
        let by1 = ((bbox >> 24) & 0xFF) as f32 / 255.0;
        assert!(bx0 <= 0.101 && by0 <= 0.201 && bx1 >= 0.899 && by1 >= 0.799);
        assert!(words.len() >= 8 && words.len() % 4 == 0);

        for b in 0..4 {
            let hdr = words[b];
            let start = (hdr & 0xFFFF) as usize;
            let count = (hdr >> 16) as usize;
            let mut prev_max_x = u32::MAX;
            for i in 0..count {
                let t = (2 + start + i) * 4;
                let max_x = words[t + 3] & 0xFFFF;
                assert!(max_x <= prev_max_x, "H-band {b} not descending");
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
                assert!(max_y <= prev_max_y, "V-band {b} not descending");
                prev_max_y = max_y;
            }
        }

        let (sprite_bbox, _) = encode_banded_glyph_texels(&raw_curves, 0, 2, true);
        assert_eq!(sprite_bbox, FULL_CELL_BBOX_U32);
    }

    #[test]
    fn banded_encoder_omits_axis_parallel_degenerate_curves() {
        // Curve 0: purely horizontal (y constant = 0.5) -> omitted from H-bands, kept in V-bands.
        // Curve 1: purely vertical (x constant = 0.5) -> omitted from V-bands, kept in H-bands.
        let raw_curves = vec![
            quant(0.2),
            quant(0.5),
            quant(0.5),
            quant(0.5),
            quant(0.8),
            quant(0.5),
            0,
            0,
            quant(0.5),
            quant(0.2),
            quant(0.5),
            quant(0.5),
            quant(0.5),
            quant(0.8),
            0,
            0,
        ];
        let (_, words) = encode_banded_glyph_texels(&raw_curves, 0, 2, false);
        let h_total: u32 = (0..4).map(|b| words[b] >> 16).sum();
        let v_total: u32 = (0..4).map(|b| words[4 + b] >> 16).sum();
        assert!(h_total > 0 && v_total > 0);
        // Every H-band entry must be the vertical curve (x == 0.5).
        for b in 0..4 {
            let start = (words[b] & 0xFFFF) as usize;
            let count = (words[b] >> 16) as usize;
            for i in 0..count {
                let t = (2 + start + i) * 4;
                let p0x = words[t] & 0xFFFF;
                let p2x = words[t + 2] & 0xFFFF;
                assert_eq!(p0x, quant(0.5));
                assert_eq!(p2x, quant(0.5));
            }
        }
        // Every V-band entry must be the horizontal curve (y == 0.5).
        for b in 0..4 {
            let start = (words[4 + b] & 0xFFFF) as usize;
            let count = (words[4 + b] >> 16) as usize;
            for i in 0..count {
                let t = (2 + start + i) * 4;
                let p0y = words[t] >> 16;
                let p2y = words[t + 2] >> 16;
                assert_eq!(p0y, quant(0.5));
                assert_eq!(p2y, quant(0.5));
            }
        }
    }

    #[test]
    fn banded_buffer_syncs_and_grows_incrementally() {
        let fonts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
        let specs = crate::default_font_chain_lazy(&fonts_dir, crate::MONASPACE_NEON_FAMILY);
        let mut atlas = FontAtlas::load(&specs).expect("load bundled font chain");
        let fam = atlas.default_family();

        // Start intentionally tiny (1 row each) so syncing ASCII + sprites forces growth.
        let mut banded = BandedSlugBuffer::new(1, 1);
        let empty = banded.sync_slots(&atlas, 0..0);
        assert!(!empty.is_dirty());

        for ch in ('!'..='~').chain("─│┌┐└┘█░▒▓".chars()) {
            let _ = atlas.glyph(fam, crate::Face::Regular, ch);
        }
        let n = atlas.slot_count();
        assert!(n > 90, "expected >90 slots, got {n}");

        let dirty = banded.sync_slots(&atlas, 0..n);
        assert!(dirty.is_dirty());
        assert_eq!(dirty.glyphmap.texel_range, Some(0..n));
        assert!(banded.curve_texel_count() > 0);
        assert!(dirty.curves.grew, "tiny 1-row curve buffer must grow");
        assert!(banded.curve_texture().height >= 2);

        // Verify a representative ASCII outline slot got a tight non-zero bbox, and a sprite kept full domain.
        let a_slot = atlas.glyph(fam, crate::Face::Regular, 'A');
        let a_entry = banded.map_entry(a_slot);
        assert_eq!(a_entry[2], GLYPH_MODE_OUTLINE);
        assert!(a_entry[1] > 0);
        assert_ne!(a_entry[3], 0);
        assert_ne!(a_entry[3], FULL_CELL_BBOX_U32);

        let shade_slot = atlas.glyph(fam, crate::Face::Regular, '░');
        let shade_entry = banded.map_entry(shade_slot);
        assert_eq!(shade_entry[2], GLYPH_MODE_SPRITE);
        assert!(shade_entry[1] > 0);
        assert_eq!(shade_entry[3], atlas.map_entry(shade_slot)[3]);
    }
}
