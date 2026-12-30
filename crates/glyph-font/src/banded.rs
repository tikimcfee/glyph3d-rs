//! 4×4 banded Slug curve encoder and CPU backing buffers for the unified `glyph_field_derived`
//! shader (`SharedGlyphAtlas` / `glyph-engine` / `glyph-compose`).
//!
//! Re-encodes un-banded `FontAtlas` quadratic Bezier curves (2 `RGBA32Uint` texels per curve)
//! into a 1-texel-per-curve (16 B) 4-horizontal / 4-vertical banded layout with tight outward-rounded
//! `u8` bounding boxes and descending `max_x` / `max_y` sort order for fragment early-out.
//!
//! ## Unified `glyphmap` (`Rgba32Uint` 2D, 1024 wide) Layout
//! Matches `glyph_field::pack_glyphmap_texel` and `glyph_field_derived.wgsl`:
//! - `info.x`: `band_start` (texel offset into `curves`, or `0` for bitmap/blank/empty)
//! - `info.y`: `(curve_count & 0xFFFF) | ((mode & 0xFF) << 16)`
//! - `info.z`: `advance_em.to_bits()` (exact IEEE-754 `f32` advance in em units — eliminates the
//!   legacy `glyph_advances` vertex SSBO)
//! - `info.w`:
//!   - `GLYPH_MODE_OUTLINE (0)`: conservative outward-rounded 4×`u8` tight bbox
//!     `[bx0, by0, bx1, by1]` (`bx0 * 257 <= min_u16`, `bx1 * 257 >= max_u16`), or `0` if empty
//!   - `GLYPH_MODE_BITMAP (1)`: `sparse_emoji_idx` (or `0xFFFF_FFFF` `NO_CELL`)
//!   - `GLYPH_MODE_SPRITE (3)`: sprite alpha argument (`0..=255`) in the low byte (bands span `[0, 1]^2`)
//!   - `GLYPH_MODE_INK (4)`: [`FULL_CELL_BBOX_U32`] (`0xFFFF_0000`, bands span the full `[0, 1]^2` hull)
//!
//! ## `curves` (`Rgba32Uint` 2D, 1024 wide) Layout
//! For `GLYPH_MODE_OUTLINE (0)` and `GLYPH_MODE_SPRITE (3)`:
//! - `curves[band_start + 0]`: 4 horizontal band headers `(offset_u16 | (count_u16 << 16))`
//!   relative to `band_start + 2`, sorted descending by `max_x` (purely horizontal curves omitted).
//! - `curves[band_start + 1]`: 4 vertical band headers `(offset_u16 | (count_u16 << 16))`
//!   relative to `band_start + 2`, sorted descending by `max_y` (purely vertical curves omitted).
//! - `curves[band_start + 2 + i]`: 1 texel (4 × `u32`) per band-curve entry:
//!   `[p0x | (p0y << 16), p1x | (p1y << 16), p2x | (p2y << 16), max_x | (max_y << 16)]`.
//!
//! For `GLYPH_MODE_INK (4)`:
//! - `curves[band_start + 0]`: 1 inline ink-bounds header texel
//!   `[ink_origin_x_em.to_bits(), ink_origin_y_em.to_bits(), ink_width_em.to_bits(), ink_height_em.to_bits()]`.
//! - `curves[band_start + 1]`: 4 horizontal band headers relative to `band_start + 3`.
//! - `curves[band_start + 2]`: 4 vertical band headers relative to `band_start + 3`.
//! - `curves[band_start + 3 + i]`: 1 texel (4 × `u32`) per band-curve entry normalized tightly
//!   to the glyph's control-point hull `[0, 1]^2`.

use std::ops::Range;

use crate::atlas::FontAtlas;
use crate::buffer::{TextureBacking, TextureDirty};
use crate::constants::{
    BLANK_SLOT, GLYPH_MODE_BITMAP, GLYPH_MODE_INK, GLYPH_MODE_OUTLINE, GLYPH_MODE_SPRITE,
    TEXTURE_WIDTH, U32S_PER_CURVE, U32S_PER_TEXEL,
};
use crate::encode::InkBounds;

/// Maximum curves encoded per glyph, matching the fragment shaders' `MAX_CURVES` safety bound.
pub const MAX_BANDED_CURVES: u32 = 512;

/// Packed full-cell `[0, 0, 255, 255]` bounding box used for cell sprites and empty outlines.
pub const FULL_CELL_BBOX_U32: u32 = 0xFFFF_0000;

/// Pack one unified `glyphmap` (`Rgba32Uint`) texel matching `glyph_field::pack_glyphmap_texel`
/// and `glyph_field_derived.wgsl`.
#[inline]
#[must_use]
pub const fn pack_banded_glyphmap_texel(
    band_start: u32,
    curve_count: u32,
    mode: u32,
    advance_em: f32,
    extra: u32,
) -> [u32; 4] {
    [
        band_start,
        (curve_count & 0xFFFF) | ((mode & 0xFF) << 16),
        advance_em.to_bits(),
        extra,
    ]
}

/// Extract the 16-bit curve count from a packed unified `glyphmap` texel.
#[inline]
#[must_use]
pub const fn banded_curve_count(entry: [u32; 4]) -> u32 {
    entry[1] & 0xFFFF
}

/// Extract the 8-bit glyph mode tag (`0=outline`, `1=bitmap`, `2=blank`, `3=sprite`) from a
/// packed unified `glyphmap` texel.
#[inline]
#[must_use]
pub const fn banded_mode(entry: [u32; 4]) -> u32 {
    (entry[1] >> 16) & 0xFF
}

/// Extract the IEEE-754 `f32` em-space advance from a packed unified `glyphmap` texel.
#[inline]
#[must_use]
pub fn banded_advance_em(entry: [u32; 4]) -> f32 {
    f32::from_bits(entry[2])
}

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

/// Packed curve coordinates and per-axis bounds used during 4×4 band binning.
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

/// Reusable per-slot band-binning scratch buffers retained on [`BandedSlugBuffer`] so
/// [`BandedSlugBuffer::sync_slots`] performs zero per-slot heap allocations in steady state.
#[derive(Default)]
struct BandScratch {
    curves: Vec<PackedBandCurve>,
    h_bands: [Vec<PackedBandCurve>; 4],
    v_bands: [Vec<PackedBandCurve>; 4],
}

impl BandScratch {
    /// Populate `self.h_bands` and `self.v_bands` from `raw_curves[curve_start..+curve_count]`,
    /// returning `(bbox_u32, total_texels)` ready to pack into a flat `RGBA32Uint` slice.
    fn prepare(
        &mut self,
        raw_curves: &[u32],
        curve_start: u32,
        curve_count: u32,
        full_cell_domain: bool,
    ) -> (u32, usize) {
        self.curves.clear();
        for band in &mut self.h_bands {
            band.clear();
        }
        for band in &mut self.v_bands {
            band.clear();
        }

        let count = curve_count.min(MAX_BANDED_CURVES) as usize;
        if self.curves.capacity() < count {
            self.curves.reserve(count - self.curves.len());
        }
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
            self.curves.push(PackedBandCurve {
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

        let (bx0_u8, by0_u8, bx1_u8, by1_u8) = if full_cell_domain || self.curves.is_empty() {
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

        for &curve in &self.curves {
            // Purely horizontal curves never cross a horizontal ray; purely vertical never cross vertical.
            if !(curve.p0y == curve.p1y && curve.p1y == curve.p2y) {
                let cy0 = curve.min_y as f32 / 65535.0;
                let cy1 = curve.max_y as f32 / 65535.0;
                for (b, band) in self.h_bands.iter_mut().enumerate() {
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
                for (b, band) in self.v_bands.iter_mut().enumerate() {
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

        for band in &mut self.h_bands {
            band.sort_unstable_by_key(|a| std::cmp::Reverse(a.max_x));
        }
        for band in &mut self.v_bands {
            band.sort_unstable_by_key(|a| std::cmp::Reverse(a.max_y));
        }

        let total_entries: usize = self.h_bands.iter().chain(&self.v_bands).map(Vec::len).sum();
        (bbox_u32, 2 + total_entries)
    }

    /// Pack the prepared 2 header texels + sorted H/V band entries directly into `dst`
    /// (must have length `total_texels * U32S_PER_TEXEL`).
    fn write_into(&self, dst: &mut [u32]) {
        let mut cursor = 0u32;
        for (i, band) in self.h_bands.iter().enumerate() {
            let cnt = band.len() as u32;
            dst[i] = (cursor & 0xFFFF) | ((cnt & 0xFFFF) << 16);
            cursor += cnt;
        }
        for (i, band) in self.v_bands.iter().enumerate() {
            let cnt = band.len() as u32;
            dst[4 + i] = (cursor & 0xFFFF) | ((cnt & 0xFFFF) << 16);
            cursor += cnt;
        }
        let mut w = 8usize;
        for band in self.h_bands.iter().chain(&self.v_bands) {
            for c in band {
                dst[w] = c.p0x | (c.p0y << 16);
                dst[w + 1] = c.p1x | (c.p1y << 16);
                dst[w + 2] = c.p2x | (c.p2y << 16);
                dst[w + 3] = c.max_x | (c.max_y << 16);
                w += 4;
            }
        }
    }
}

/// CPU-side backing buffers for the 4×4 banded Slug `curves` and `glyphmap` `RGBA32Uint` textures.
///
/// Renderers such as `glyph-compose` sync newly encoded [`FontAtlas`] slots into this buffer
/// and upload only the returned [`BandedDirty`] spans to their GPU textures.
pub struct BandedSlugBuffer {
    curve_data: Vec<u32>,
    curve_rows: u32,
    curve_texels: u32,
    curve_gen: u64,
    map_data: Vec<u32>,
    map_rows: u32,
    map_gen: u64,
    scratch: BandScratch,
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
            scratch: BandScratch::default(),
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

    /// Read the unified banded glyphmap entry
    /// `[band_start, (curve_count & 0xFFFF) | ((mode & 0xFF) << 16), advance_em.to_bits(), extra]`
    /// for `slot`, or `[0; 4]` if `slot` is out of bounds.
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
        self.sync_slots_within(atlas, slot_range, u32::MAX).0
    }

    /// [`Self::sync_slots`] for buffers that may not pass `max_rows` rows each (a device's
    /// largest texture, or a budget below it). Encoding stops before the first slot whose
    /// curves would not fit, and the second value returned is that slot: the end of
    /// `slot_range` when everything fit.
    ///
    /// Neither buffer grows past `max_rows` rows, however many slots are asked for. The slots
    /// from the stop on keep the blank entry a slot starts with, inside the glyphmap as far as
    /// that reaches, so they draw nothing. The curves texture holds whole slots only.
    pub fn sync_slots_within(
        &mut self,
        atlas: &FontAtlas,
        slot_range: Range<u32>,
        max_rows: u32,
    ) -> (BandedDirty, u32) {
        let max_rows = max_rows.max(1);
        let cap_texels = u64::from(TEXTURE_WIDTH) * u64::from(max_rows);
        // Rows to hold `need` texels: doubled from `rows`, and never past `max_rows`.
        let grown = |rows: u32, need: u64| -> u32 {
            let mut rows = rows.max(1);
            while u64::from(TEXTURE_WIDTH) * u64::from(rows) < need && rows < max_rows {
                rows = rows.saturating_mul(2).min(max_rows);
            }
            rows
        };
        // A slot past the last entry the glyphmap may hold is not encoded either.
        let slot_end = u64::from(slot_range.end)
            .min(cap_texels.max(u64::from(TEXTURE_WIDTH) * u64::from(self.map_rows)))
            as u32;
        if slot_range.start >= slot_end {
            return (
                BandedDirty {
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
                },
                slot_range.start.min(slot_range.end),
            );
        }

        let raw_curves = atlas.curve_texture().data;
        let curve_lo = self.curve_texels;
        let mut curve_grew = false;
        let mut map_grew = false;

        // The glyphmap covers every slot it can, encoded below or not: one that is not reads
        // as blank from inside the texture, which every backend agrees on.
        let map_rows = grown(self.map_rows, u64::from(slot_end));
        if map_rows > self.map_rows {
            self.map_rows = map_rows;
            self.map_data.resize(
                (TEXTURE_WIDTH as usize) * (map_rows as usize) * (U32S_PER_TEXEL as usize),
                0,
            );
            self.map_gen += 1;
            map_grew = true;
        }

        let default_metrics = atlas.family_metrics(atlas.default_family());
        let default_em = default_metrics.extents.em_height();
        let default_sprite_adv = default_metrics.aspect;
        let default_bitmap_adv = if default_em > 0.0 {
            ((2 * default_metrics.advance_fu) as f64 / default_em) as f32
        } else {
            2.0 * default_metrics.aspect
        };

        let mut stop = slot_end;
        for slot in slot_range.start..slot_end {
            let entry = atlas.map_entry(slot);
            let [curve_start, curve_count, mode, arg] = entry;
            let mut advance_em = atlas.slot_advance_em(slot);
            if advance_em == 0.0 && slot != BLANK_SLOT {
                if mode == GLYPH_MODE_SPRITE {
                    advance_em = default_sprite_adv;
                } else if mode == GLYPH_MODE_BITMAP {
                    advance_em = default_bitmap_adv;
                }
            }
            let is_ink_mode = mode == GLYPH_MODE_INK;
            let ink_bounds = if is_ink_mode {
                atlas.slot_ink_bounds(slot)
            } else {
                None
            };
            let is_banded_curve_slot = curve_count > 0
                && (mode == GLYPH_MODE_OUTLINE
                    || mode == GLYPH_MODE_SPRITE
                    || (is_ink_mode && ink_bounds.is_some()));
            let mapped = if is_banded_curve_slot {
                let full_domain = mode == GLYPH_MODE_SPRITE || is_ink_mode;
                let (bbox_u32, band_texels_count) =
                    self.scratch
                        .prepare(raw_curves, curve_start, curve_count, full_domain);
                let header_texels = usize::from(is_ink_mode);
                let total_texels = header_texels + band_texels_count;
                let header_words = header_texels * (U32S_PER_TEXEL as usize);
                let total_words = total_texels * (U32S_PER_TEXEL as usize);
                let base_texel = self.curve_texels;
                let end_texel = u64::from(base_texel) + total_texels as u64;
                if end_texel > cap_texels {
                    stop = slot;
                    break;
                }
                let end_texel = end_texel as u32;
                let curve_rows = grown(self.curve_rows, u64::from(end_texel));
                if curve_rows > self.curve_rows {
                    self.curve_rows = curve_rows;
                    self.curve_data.resize(
                        (TEXTURE_WIDTH as usize)
                            * (curve_rows as usize)
                            * (U32S_PER_TEXEL as usize),
                        0,
                    );
                    self.curve_gen += 1;
                    curve_grew = true;
                }
                let dst_word = (base_texel as usize) * (U32S_PER_TEXEL as usize);
                if let Some(bounds) = ink_bounds {
                    self.curve_data[dst_word..dst_word + 4]
                        .copy_from_slice(&bounds.to_header_texel());
                }
                self.scratch.write_into(
                    &mut self.curve_data[dst_word + header_words..dst_word + total_words],
                );
                self.curve_texels = end_texel;
                let capped_count = curve_count.min(MAX_BANDED_CURVES);
                let extra = if mode == GLYPH_MODE_OUTLINE {
                    bbox_u32
                } else if is_ink_mode {
                    FULL_CELL_BBOX_U32
                } else {
                    arg
                };
                pack_banded_glyphmap_texel(base_texel, capped_count, mode, advance_em, extra)
            } else if slot == BLANK_SLOT {
                [0, 0, 0, 0]
            } else {
                pack_banded_glyphmap_texel(0, 0, mode, advance_em, arg)
            };
            let dst = (slot as usize) * (U32S_PER_TEXEL as usize);
            self.map_data[dst..dst + 4].copy_from_slice(&mapped);
        }

        let curve_hi = self.curve_texels;
        (
            BandedDirty {
                curves: TextureDirty {
                    texel_range: (curve_hi > curve_lo).then_some(curve_lo..curve_hi),
                    generation: self.curve_gen,
                    grew: curve_grew,
                },
                glyphmap: TextureDirty {
                    texel_range: (stop > slot_range.start).then_some(slot_range.start..stop),
                    generation: self.map_gen,
                    grew: map_grew,
                },
            },
            stop,
        )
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
    let mut scratch = BandScratch::default();
    let (bbox_u32, total_texels) =
        scratch.prepare(raw_curves, curve_start, curve_count, full_cell_domain);
    let mut out = vec![0u32; total_texels * (U32S_PER_TEXEL as usize)];
    scratch.write_into(&mut out);
    (bbox_u32, out)
}

/// Encode one `GLYPH_MODE_INK` glyph's un-banded curves (`raw_curves`) plus its inline
/// 1-texel [`InkBounds`] header into flat `RGBA32Uint` texel words:
/// - texel `0`: inline ink-bounds header `[ink_origin_x_em, ink_origin_y_em, ink_width_em, ink_height_em]`
/// - texel `1`: 4 H-band headers (offsets relative to texel `3`)
/// - texel `2`: 4 V-band headers (offsets relative to texel `3`)
/// - texels `3..`: 1 texel (16 B) per band-curve entry
#[must_use]
pub fn encode_banded_ink_glyph_texels(
    raw_curves: &[u32],
    curve_start: u32,
    curve_count: u32,
    ink_bounds: InkBounds,
) -> Vec<u32> {
    let mut scratch = BandScratch::default();
    let (_bbox_u32, band_texels_count) =
        scratch.prepare(raw_curves, curve_start, curve_count, true);
    let total_words = (1 + band_texels_count) * (U32S_PER_TEXEL as usize);
    let mut out = vec![0u32; total_words];
    out[0..4].copy_from_slice(&ink_bounds.to_header_texel());
    scratch.write_into(&mut out[4..]);
    out
}

/// Unpack the inline [`InkBounds`] header texel stored at `curves[band_start + 0]` for a
/// `GLYPH_MODE_INK` slot.
#[inline]
#[must_use]
pub const fn unpack_banded_ink_header(texel: [u32; 4]) -> InkBounds {
    InkBounds::from_header_texel(texel)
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

        // Verify a representative ASCII outline slot got unified packing: tight non-zero bbox,
        // exact advance_em bit round-trip in .z, mode 0 + curve_count in .y.
        let a_slot = atlas.glyph(fam, crate::Face::Regular, 'A');
        let a_entry = banded.map_entry(a_slot);
        assert_eq!(banded_mode(a_entry), GLYPH_MODE_OUTLINE);
        assert!(banded_curve_count(a_entry) > 0);
        assert_eq!(
            banded_advance_em(a_entry).to_bits(),
            atlas.slot_advance_em(a_slot).to_bits()
        );
        assert!(banded_advance_em(a_entry) > 0.0);
        assert_ne!(a_entry[3], 0);
        assert_ne!(a_entry[3], FULL_CELL_BBOX_U32);

        // Verify a sprite keeps alpha arg in .w, mode 3 in .y, and family aspect in .z.
        let shade_slot = atlas.glyph(fam, crate::Face::Regular, '░');
        let shade_entry = banded.map_entry(shade_slot);
        assert_eq!(banded_mode(shade_entry), GLYPH_MODE_SPRITE);
        assert!(banded_curve_count(shade_entry) > 0);
        assert_eq!(
            banded_advance_em(shade_entry).to_bits(),
            atlas.family_metrics(fam).aspect.to_bits()
        );
        assert_eq!(shade_entry[3], atlas.map_entry(shade_slot)[3]);

        // Blank slot 0 stays [0; 4].
        assert_eq!(banded.map_entry(BLANK_SLOT), [0, 0, 0, 0]);
    }

    #[test]
    fn banded_buffer_packs_bitmap_emoji_sparse_idx_and_advance_em() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let specs = crate::default_font_chain_lazy(&root.join("assets/fonts"), "cousine");
        let emoji =
            crate::EmojiSheetIndex::load(&root.join("assets/atlas/emoji-sheet.bin")).expect("g3es");
        let mut atlas = FontAtlas::load(&specs)
            .expect("load font chain")
            .with_emoji_source(emoji);
        let fam = atlas.default_family();
        let fm = atlas.family_metrics(fam);

        let rocket_slot = atlas.glyph(fam, crate::Face::Regular, '🚀');
        assert!(atlas.is_bitmap_slot(rocket_slot));
        let expected_cell = atlas.bitmap_cell(rocket_slot).expect("bitmap cell");

        let mut banded = BandedSlugBuffer::new(1, 1);
        let dirty = banded.sync_slots(&atlas, 0..atlas.slot_count());
        assert!(dirty.glyphmap.is_dirty());

        let entry = banded.map_entry(rocket_slot);
        assert_eq!(entry[0], 0, "bitmap band_start must be 0");
        assert_eq!(banded_curve_count(entry), 0, "bitmap curve_count must be 0");
        assert_eq!(banded_mode(entry), GLYPH_MODE_BITMAP);
        let expected_adv = ((2 * fm.advance_fu) as f64 / fm.extents.em_height()) as f32;
        assert_eq!(
            banded_advance_em(entry).to_bits(),
            expected_adv.to_bits(),
            "bitmap advance_em must round-trip in glyphmap.z"
        );
        assert_eq!(
            entry[3], expected_cell,
            "bitmap extra must hold emoji cell/sparse idx"
        );
    }

    #[test]
    fn a_bounded_sync_stops_before_the_first_slot_that_does_not_fit() {
        const ROWS: u32 = 3;
        let fonts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
        let specs = crate::default_font_chain_lazy(&fonts_dir, crate::MONASPACE_NEON_FAMILY);
        let mut atlas = FontAtlas::load(&specs).expect("load bundled font chain");
        let fam = atlas.default_family();
        for cp in (0x21u32..0x7f).chain(0xa1..0x180).chain(0x391..0x3ca) {
            let _ = atlas.glyph_u32(fam, crate::Face::Regular, cp);
        }
        let n = atlas.slot_count();

        // Everything, with no bound: what the bounded buffer is held against.
        let mut whole = BandedSlugBuffer::new(1, 1);
        let _ = whole.sync_slots(&atlas, 0..n);
        assert!(
            whole.curve_texture().height > 2 * ROWS,
            "{n} slots took {} rows: too few to bound",
            whole.curve_texture().height
        );

        let mut bounded = BandedSlugBuffer::new(1, 1);
        let (dirty, stop) = bounded.sync_slots_within(&atlas, 0..n, ROWS);
        assert!(0 < stop && stop < n, "stopped at {stop} of {n}");
        assert_eq!(bounded.curve_texture().height, ROWS);
        assert!(bounded.curve_texel_count() <= ROWS * TEXTURE_WIDTH);
        assert_eq!(dirty.glyphmap.texel_range, Some(0..stop));
        assert_eq!(
            dirty.curves.texel_range,
            Some(0..bounded.curve_texel_count())
        );

        // What fit is what the unbounded buffer holds for the same slots, word for word.
        for slot in 0..stop {
            assert_eq!(
                bounded.map_entry(slot),
                whole.map_entry(slot),
                "slot {slot}"
            );
        }
        let used = bounded.curve_texel_count() as usize * U32S_PER_TEXEL as usize;
        assert!(bounded.curve_texture().data[..used] == whole.curve_texture().data[..used]);
        // It stopped no sooner than it had to: the slot it stopped at would have begun where
        // the bounded buffer ends, and ended past the last row.
        let at_stop = whole.map_entry(stop);
        assert!(banded_curve_count(at_stop) > 0);
        assert_eq!(at_stop[0], bounded.curve_texel_count());
        let its_end = (stop + 1..n)
            .map(|slot| whole.map_entry(slot))
            .find(|entry| banded_curve_count(*entry) > 0)
            .map_or(whole.curve_texel_count(), |entry| entry[0]);
        assert!(its_end > ROWS * TEXTURE_WIDTH);

        // From the stop on: blank entries, inside the glyphmap.
        assert!(bounded.glyphmap_texture().height * TEXTURE_WIDTH >= n);
        for slot in stop..n {
            assert_eq!(bounded.map_entry(slot), [0; 4], "slot {slot}");
        }

        // Asked again, it stops at the same slot and changes nothing.
        let texels = bounded.curve_texel_count();
        let (dirty, again) = bounded.sync_slots_within(&atlas, stop..n, ROWS);
        assert_eq!(again, stop);
        assert!(!dirty.is_dirty() && !dirty.curves.grew && !dirty.glyphmap.grew);
        assert_eq!(bounded.curve_texture().height, ROWS);
        assert_eq!(bounded.curve_texel_count(), texels);

        // Given room, the rest follows, and the two buffers are the same.
        let (_, end) = bounded.sync_slots_within(&atlas, stop..n, u32::MAX);
        assert_eq!(end, n);
        assert_eq!(bounded.curve_texel_count(), whole.curve_texel_count());
        for slot in 0..n {
            assert_eq!(
                bounded.map_entry(slot),
                whole.map_entry(slot),
                "slot {slot}"
            );
        }
    }

    #[test]
    fn a_bounded_sync_holds_the_glyphmap_to_its_rows_too() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let specs = crate::default_font_chain_lazy(&root.join("assets/fonts"), "cousine");
        let emoji =
            crate::EmojiSheetIndex::load(&root.join("assets/atlas/emoji-sheet.bin")).expect("g3es");
        let mut atlas = FontAtlas::load(&specs)
            .expect("load font chain")
            .with_emoji_source(emoji);
        let fam = atlas.default_family();
        // Colour emoji: slots with a map entry and no curves, more than one glyphmap row of them.
        for cp in 0x1f300u32..0x1fb00 {
            let _ = atlas.glyph_u32(fam, crate::Face::Regular, cp);
        }
        let n = atlas.slot_count();
        assert!(
            n > TEXTURE_WIDTH + 8,
            "{n} slots: not past one glyphmap row"
        );

        let mut banded = BandedSlugBuffer::new(1, 1);
        let (dirty, stop) = banded.sync_slots_within(&atlas, 0..n, 1);
        assert_eq!(stop, TEXTURE_WIDTH, "the first slot past the one row");
        assert_eq!(banded.glyphmap_texture().height, 1);
        assert_eq!(dirty.glyphmap.texel_range, Some(0..TEXTURE_WIDTH));
        assert!(!dirty.glyphmap.grew);
        let last = banded.map_entry(TEXTURE_WIDTH - 1);
        assert_eq!(banded_mode(last), GLYPH_MODE_BITMAP);
        assert_eq!(banded.map_entry(TEXTURE_WIDTH), [0; 4]);

        // The slots past the row are asked for again, and refused again.
        let (dirty, again) = banded.sync_slots_within(&atlas, stop..n, 1);
        assert_eq!(again, stop);
        assert!(!dirty.is_dirty());
        assert_eq!(banded.glyphmap_texture().height, 1);

        // A glyphmap that already has more rows than the limit keeps them, and takes the
        // slots they hold: the limit is on growing.
        assert!(
            n <= 2 * TEXTURE_WIDTH,
            "{n} slots: more than two glyphmap rows"
        );
        let mut roomy = BandedSlugBuffer::new(1, 2);
        let (dirty, stop) = roomy.sync_slots_within(&atlas, 0..n, 1);
        assert_eq!(stop, n);
        assert_eq!(roomy.glyphmap_texture().height, 2);
        assert!(!dirty.glyphmap.grew);
        assert_eq!(banded_mode(roomy.map_entry(n - 1)), GLYPH_MODE_BITMAP);
    }

    #[test]
    fn sync_slots_matches_encode_banded_glyph_texels_and_reuses_scratch() {
        let fonts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
        let specs = crate::default_font_chain_lazy(&fonts_dir, crate::MONASPACE_NEON_FAMILY);
        let mut atlas = FontAtlas::load(&specs).expect("load bundled font chain");
        let fam = atlas.default_family();

        for ch in ('!'..='~').chain("─│┌┐└┘╭╮╰╯█░▒▓".chars()) {
            let _ = atlas.glyph(fam, crate::Face::Regular, ch);
        }
        let n = atlas.slot_count();

        let mut banded = BandedSlugBuffer::new(16, 2);
        let _ = banded.sync_slots(&atlas, 0..n);

        // Every outline/sprite slot synced directly into curve_data must be bit-exact with
        // encode_banded_glyph_texels.
        let raw_curves = atlas.curve_texture().data;
        let banded_curves = banded.curve_texture().data;
        for slot in 1..n {
            let raw = atlas.map_entry(slot);
            let [curve_start, curve_count, mode, _arg] = raw;
            if (mode == GLYPH_MODE_OUTLINE || mode == GLYPH_MODE_SPRITE) && curve_count > 0 {
                let (ref_bbox, ref_words) = encode_banded_glyph_texels(
                    raw_curves,
                    curve_start,
                    curve_count,
                    mode == GLYPH_MODE_SPRITE,
                );
                let entry = banded.map_entry(slot);
                let start_word = (entry[0] as usize) * (U32S_PER_TEXEL as usize);
                assert_eq!(
                    &banded_curves[start_word..start_word + ref_words.len()],
                    ref_words.as_slice(),
                    "banded curve words mismatch at slot {slot}"
                );
                if mode == GLYPH_MODE_OUTLINE {
                    assert_eq!(entry[3], ref_bbox, "bbox mismatch at slot {slot}");
                }
            }
        }

        // Steady-state reuse: re-syncing slots does not reallocate BandScratch vectors.
        let curves_ptr = banded.scratch.curves.as_ptr();
        let h_ptrs: [usize; 4] =
            std::array::from_fn(|i| banded.scratch.h_bands[i].as_ptr() as usize);
        let v_ptrs: [usize; 4] =
            std::array::from_fn(|i| banded.scratch.v_bands[i].as_ptr() as usize);
        let _ = banded.sync_slots(&atlas, 1..n);
        assert_eq!(banded.scratch.curves.as_ptr(), curves_ptr);
        for i in 0..4 {
            assert_eq!(banded.scratch.h_bands[i].as_ptr() as usize, h_ptrs[i]);
            assert_eq!(banded.scratch.v_bands[i].as_ptr() as usize, v_ptrs[i]);
        }
    }

    #[test]
    fn banded_buffer_packs_mode_ink_inline_header_and_offset_bands() {
        use skrifa::{FontRef, MetadataProvider};

        let fonts_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
        let specs = crate::default_font_chain_lazy(&fonts_dir, crate::MONASPACE_NEON_FAMILY);
        let mut atlas = FontAtlas::load(&specs).expect("load bundled font chain");
        let family = atlas.default_family();

        // Populate a cell-normalized MODE_OUTLINE slot first so MODE_OUTLINE and MODE_INK coexist.
        let cell_slot = atlas.glyph(family, crate::Face::Regular, 'A');
        let mut route = Vec::new();
        atlas.family_fallback_route(family, crate::Face::Regular, &mut route);
        let primary_font_index = route[0];
        let glyph_ids: Vec<(char, u16)> = {
            let face_data = atlas
                .font_face_data(primary_font_index)
                .expect("primary face data");
            let parsed = FontRef::from_index(face_data.font_bytes, face_data.face_index)
                .expect("parse primary face");
            ['A', 'g', '.', 'W']
                .into_iter()
                .map(|character| {
                    let glyph_id = parsed
                        .charmap()
                        .map(character)
                        .expect("mapped char")
                        .to_u32() as u16;
                    (character, glyph_id)
                })
                .collect()
        };

        let mut ink_slots = Vec::new();
        for (character, glyph_id) in glyph_ids {
            let slot = atlas.resolve_shaped_glyph(primary_font_index, glyph_id);
            assert_ne!(slot, BLANK_SLOT);
            ink_slots.push((character, slot));
        }

        let slot_count = atlas.slot_count();
        let mut banded = BandedSlugBuffer::new(4, 1);
        let dirty = banded.sync_slots(&atlas, 0..slot_count);
        assert!(dirty.is_dirty());

        // Existing MODE_OUTLINE slot must keep mode 0 and non-full tight bbox unchanged.
        let cell_entry = banded.map_entry(cell_slot);
        assert_eq!(banded_mode(cell_entry), GLYPH_MODE_OUTLINE);
        assert_ne!(cell_entry[3], FULL_CELL_BBOX_U32);

        let raw_curves = atlas.curve_texture().data;
        let banded_curves = banded.curve_texture().data;
        for &(character, slot) in &ink_slots {
            let expected_bounds = atlas
                .slot_ink_bounds(slot)
                .expect("ink slot must carry InkBounds");
            let entry = banded.map_entry(slot);
            assert_eq!(banded_mode(entry), GLYPH_MODE_INK, "char {character:?}");
            assert!(banded_curve_count(entry) > 0, "char {character:?}");
            assert_eq!(
                entry[3], FULL_CELL_BBOX_U32,
                "char {character:?} extra bbox"
            );
            assert_eq!(
                banded_advance_em(entry).to_bits(),
                atlas.slot_advance_em(slot).to_bits(),
                "char {character:?} advance_em"
            );

            // Texel at band_start + 0 must hold the exact inline InkBounds header.
            let band_start = entry[0] as usize;
            let header_word = band_start * (U32S_PER_TEXEL as usize);
            let header_texel = [
                banded_curves[header_word],
                banded_curves[header_word + 1],
                banded_curves[header_word + 2],
                banded_curves[header_word + 3],
            ];
            assert_eq!(
                unpack_banded_ink_header(header_texel),
                expected_bounds,
                "char {character:?} inline header mismatch"
            );

            // Full texel layout (inline header + H-band header + V-band header + curves) must match
            // encode_banded_ink_glyph_texels word-for-word.
            let [raw_start, raw_count, _, _] = atlas.map_entry(slot);
            let reference_words =
                encode_banded_ink_glyph_texels(raw_curves, raw_start, raw_count, expected_bounds);
            assert_eq!(
                &banded_curves[header_word..header_word + reference_words.len()],
                reference_words.as_slice(),
                "char {character:?} banded ink texels mismatch"
            );
        }

        // Verify narrow `.` vs wide `W` carry distinct em-space ink widths so the shader's
        // uniform em-space footprint scaling keeps them identical in em units.
        let dot_bounds = atlas.slot_ink_bounds(ink_slots[2].1).expect("'.' bounds");
        let wide_bounds = atlas.slot_ink_bounds(ink_slots[3].1).expect("'W' bounds");
        assert!(
            dot_bounds.ink_width_em < wide_bounds.ink_width_em * 0.5,
            "narrow '.' ({}) must have smaller ink_width_em than wide 'W' ({})",
            dot_bounds.ink_width_em,
            wide_bounds.ink_width_em
        );

        // Bounded sync (`sync_slots_within`) must account for the +1 inline header texel
        // per MODE_INK slot and stop cleanly before exceeding max_rows.
        let mut many_atlas = FontAtlas::load(&specs).expect("load bundled font chain");
        let many_family = many_atlas.default_family();
        let mut many_route = Vec::new();
        many_atlas.family_fallback_route(many_family, crate::Face::Regular, &mut many_route);
        let many_font_index = many_route[0];
        let many_glyph_ids: Vec<u16> = {
            let face_data = many_atlas
                .font_face_data(many_font_index)
                .expect("face data");
            let parsed_face =
                FontRef::from_index(face_data.font_bytes, face_data.face_index).expect("parse");
            ('!'..='~')
                .filter_map(|character| {
                    parsed_face
                        .charmap()
                        .map(character)
                        .map(|glyph_id| glyph_id.to_u32() as u16)
                })
                .collect()
        };
        for glyph_id in many_glyph_ids {
            let _ = many_atlas.resolve_shaped_glyph(many_font_index, glyph_id);
        }
        let total_slots = many_atlas.slot_count();
        let mut whole_ink = BandedSlugBuffer::new(1, 1);
        let _ = whole_ink.sync_slots(&many_atlas, 0..total_slots);
        assert!(whole_ink.curve_texture().height >= 2);

        let mut bounded_ink = BandedSlugBuffer::new(1, 1);
        let (bounded_dirty, stop_slot) =
            bounded_ink.sync_slots_within(&many_atlas, 0..total_slots, 1);
        assert!(stop_slot > 1 && stop_slot < total_slots);
        assert_eq!(bounded_ink.curve_texture().height, 1);
        assert!(bounded_ink.curve_texel_count() <= TEXTURE_WIDTH);
        assert_eq!(bounded_dirty.glyphmap.texel_range, Some(0..stop_slot));
        for slot in 0..stop_slot {
            assert_eq!(bounded_ink.map_entry(slot), whole_ink.map_entry(slot));
        }
        for slot in stop_slot..total_slots {
            assert_eq!(bounded_ink.map_entry(slot), [0; 4]);
        }
    }
}
