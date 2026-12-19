//! Pure-CPU shelf-packed glyph coverage atlas directory (zero `wgpu`).
//!
//! Tracks `(atlas_slot, width_px, height_px)` entries packed into a single 2D coverage texture
//! (`R8Unorm` on GPU) with a transparent gutter around every tile so linear filtering never bleeds
//! across neighboring glyphs. Renderers such as `glyph-compose` drain
//! [`GlyphCacheAtlas::take_bakes`] each frame and rasterize only the newly missed tiles using the
//! analytic Slug shader as the single source of truth for coverage.

use crate::fast_hash::FxHashMap;

/// Maximum `FontAtlas` slot index mirrored in the flat first-tier lookup table (`65,536 × 8 B`
/// = `512 KiB` upper bound; huge synthetic slot IDs fall through to [`GlyphCacheAtlas::entries`]).
const FAST_SLOT_CAP: usize = 65_536;

/// Sentinel entry in [`GlyphCacheAtlas::fast_by_slot`] (`width_px == 0` is never accepted).
const EMPTY_FAST_ENTRY: GlyphCacheEntry = GlyphCacheEntry {
    x: 0,
    y: 0,
    width_px: 0,
    height_px: 0,
};

/// Default transparent gutter (in texels) reserved on every side of each cached glyph tile.
pub const CACHE_GUTTER_PX: u16 = 1;

/// Default maximum cached glyph tile width in physical pixels (covers wide 2-column chars up to
/// 64 px tall monospace cells). Larger glyphs fall back to analytic Slug so they never clip.
pub const CACHE_MAX_GLYPH_W: u16 = 128;

/// Default maximum cached glyph tile height in physical pixels. Larger glyphs fall back to
/// analytic Slug so they never clip.
pub const CACHE_MAX_GLYPH_H: u16 = 64;

/// Cache lookup key for one rasterised glyph tile at a specific physical pixel size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphCacheKey {
    /// `FontAtlas` slot index (must be non-zero).
    pub slot: u32,
    /// Physical pixel width of the glyph cell (`1..=max_glyph_w`).
    pub width_px: u16,
    /// Physical pixel height of the glyph cell (`1..=max_glyph_h`).
    pub height_px: u16,
}

/// Allocated inner pixel rect of a cached glyph inside the coverage atlas (excluding its gutter).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphCacheEntry {
    pub x: u16,
    pub y: u16,
    pub width_px: u16,
    pub height_px: u16,
}

impl GlyphCacheEntry {
    /// Pack `(x, y)` into one `u32` (`x | (y << 16)`) for `CellInstance::slot` in
    /// `stage_cells_cached.wgsl`.
    #[must_use]
    pub const fn pack_xy(&self) -> u32 {
        (self.x as u32) | ((self.y as u32) << 16)
    }
}

/// One newly allocated glyph tile waiting to be rasterised into the GPU coverage atlas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingGlyphBake {
    pub key: GlyphCacheKey,
    pub entry: GlyphCacheEntry,
}

/// Drained work returned by [`GlyphCacheAtlas::take_bakes`] for one GPU bake pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlyphCacheSync {
    /// Whether the GPU coverage texture must be cleared to transparent (`0.0`) before baking.
    pub needs_clear: bool,
    /// Newly allocated glyph tiles to rasterise into the coverage texture.
    pub bakes: Vec<PendingGlyphBake>,
}

impl GlyphCacheSync {
    /// Whether any GPU work (clear or bake) is required before sampling the atlas.
    #[must_use]
    pub fn has_work(&self) -> bool {
        self.needs_clear || !self.bakes.is_empty()
    }
}

#[derive(Clone, Copy, Debug)]
struct Shelf {
    y: u16,
    height: u16,
    cursor_x: u16,
}

/// Shelf-packed 2D coverage-atlas directory with wrap-on-full epoch invalidation.
pub struct GlyphCacheAtlas {
    width: u16,
    height: u16,
    gutter: u16,
    max_glyph_w: u16,
    max_glyph_h: u16,
    epoch: u64,
    needs_clear: bool,
    shelves: Vec<Shelf>,
    next_shelf_y: u16,
    entries: FxHashMap<GlyphCacheKey, GlyphCacheEntry>,
    /// Flat MRU first-tier cache indexed by `key.slot` (`EMPTY_FAST_ENTRY` when unpopulated).
    fast_by_slot: Vec<GlyphCacheEntry>,
    pending_bakes: Vec<PendingGlyphBake>,
}

impl GlyphCacheAtlas {
    /// Create an empty cache directory for a `width × height` coverage texture using the default
    /// [`CACHE_GUTTER_PX`], [`CACHE_MAX_GLYPH_W`], and [`CACHE_MAX_GLYPH_H`] limits.
    #[must_use]
    pub fn new(width: u16, height: u16) -> Self {
        Self::with_caps(
            width,
            height,
            CACHE_GUTTER_PX,
            CACHE_MAX_GLYPH_W,
            CACHE_MAX_GLYPH_H,
        )
    }

    /// Create an empty cache directory with explicit gutter and maximum per-glyph tile caps.
    #[must_use]
    pub fn with_caps(
        width: u16,
        height: u16,
        gutter: u16,
        max_glyph_w: u16,
        max_glyph_h: u16,
    ) -> Self {
        Self {
            width,
            height,
            gutter,
            max_glyph_w,
            max_glyph_h,
            epoch: 1,
            needs_clear: true,
            shelves: Vec::new(),
            next_shelf_y: 0,
            entries: FxHashMap::default(),
            fast_by_slot: Vec::new(),
            pending_bakes: Vec::new(),
        }
    }

    /// Texture width in texels.
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.width
    }

    /// Texture height in texels.
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    /// Transparent gutter width in texels reserved on each of the four sides of a glyph tile.
    #[must_use]
    pub const fn gutter(&self) -> u16 {
        self.gutter
    }

    /// Maximum accepted glyph tile width in physical pixels.
    #[must_use]
    pub const fn max_glyph_w(&self) -> u16 {
        self.max_glyph_w
    }

    /// Maximum accepted glyph tile height in physical pixels.
    #[must_use]
    pub const fn max_glyph_h(&self) -> u16 {
        self.max_glyph_h
    }

    /// Monotonically increasing generation bumped on every [`Self::clear`] / full-atlas wrap.
    /// Callers key cached instance buffers on `epoch()` so a wrap never samples stale tiles.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Number of currently live cached glyph entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no glyph entries are currently cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up `key` without allocating.
    #[inline]
    #[must_use]
    pub fn get(&self, key: GlyphCacheKey) -> Option<GlyphCacheEntry> {
        if key.width_px == 0 || key.height_px == 0 {
            return None;
        }
        if let Some(&entry) = self.fast_by_slot.get(key.slot as usize) {
            if entry.width_px == key.width_px && entry.height_px == key.height_px {
                return Some(entry);
            }
        }
        self.entries.get(&key).copied()
    }

    /// Whether `key` fits within the cache's non-empty slot and tile-size caps.
    #[must_use]
    pub const fn accepts(&self, key: GlyphCacheKey) -> bool {
        if key.slot == 0
            || key.width_px == 0
            || key.height_px == 0
            || key.width_px > self.max_glyph_w
            || key.height_px > self.max_glyph_h
        {
            return false;
        }
        let Some(pad) = self.gutter.checked_mul(2) else {
            return false;
        };
        let (Some(padded_w), Some(padded_h)) = (
            key.width_px.checked_add(pad),
            key.height_px.checked_add(pad),
        ) else {
            return false;
        };
        padded_w <= self.width && padded_h <= self.height
    }

    /// Return the cached entry for `key`, allocating and queuing a [`PendingGlyphBake`] on miss.
    ///
    /// Returns `None` when `key` exceeds [`Self::accepts`] (e.g. `slot == 0` or an oversized glyph
    /// above `max_glyph_w` / `max_glyph_h`); callers fall back to analytic Slug for that glyph.
    /// When the atlas is full, calls [`Self::clear`] (bumping [`Self::epoch`]) and packs `key`
    /// into the freshly cleared atlas.
    #[inline]
    pub fn get_or_insert(&mut self, key: GlyphCacheKey) -> Option<GlyphCacheEntry> {
        if key.slot == 0 || key.width_px == 0 || key.height_px == 0 {
            return None;
        }
        let slot_idx = key.slot as usize;
        if let Some(&entry) = self.fast_by_slot.get(slot_idx) {
            if entry.width_px == key.width_px && entry.height_px == key.height_px {
                return Some(entry);
            }
        }
        self.get_or_insert_slow(key)
    }

    #[cold]
    #[inline(never)]
    fn get_or_insert_slow(&mut self, key: GlyphCacheKey) -> Option<GlyphCacheEntry> {
        if !self.accepts(key) {
            return None;
        }
        let slot_idx = key.slot as usize;
        if let Some(&entry) = self.entries.get(&key) {
            self.record_fast_slot(slot_idx, entry);
            return Some(entry);
        }
        let entry = match self.try_alloc(key.width_px, key.height_px) {
            Some(entry) => entry,
            None => {
                self.clear();
                self.try_alloc(key.width_px, key.height_px)?
            }
        };
        self.entries.insert(key, entry);
        self.record_fast_slot(slot_idx, entry);
        self.pending_bakes.push(PendingGlyphBake { key, entry });
        Some(entry)
    }

    #[inline]
    fn record_fast_slot(&mut self, slot_idx: usize, entry: GlyphCacheEntry) {
        if slot_idx < FAST_SLOT_CAP {
            if slot_idx >= self.fast_by_slot.len() {
                self.fast_by_slot.resize(slot_idx + 1, EMPTY_FAST_ENTRY);
            }
            self.fast_by_slot[slot_idx] = entry;
        }
    }

    /// Drop every cached glyph entry, bump [`Self::epoch`], and mark the GPU texture to clear.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.fast_by_slot.clear();
        self.shelves.clear();
        self.pending_bakes.clear();
        self.next_shelf_y = 0;
        self.epoch = self.epoch.wrapping_add(1).max(1);
        self.needs_clear = true;
    }

    /// Drain pending clear/bake work since the previous call.
    pub fn take_bakes(&mut self) -> GlyphCacheSync {
        let needs_clear = self.needs_clear;
        self.needs_clear = false;
        let bakes = std::mem::take(&mut self.pending_bakes);
        GlyphCacheSync { needs_clear, bakes }
    }

    fn try_alloc(&mut self, width_px: u16, height_px: u16) -> Option<GlyphCacheEntry> {
        let pad = self.gutter.saturating_mul(2);
        let padded_w = width_px.checked_add(pad)?;
        let padded_h = height_px.checked_add(pad)?;
        if padded_w > self.width || padded_h > self.height {
            return None;
        }

        // Best-fit existing shelf whose height matches within +50% (or +4 px for small glyphs)
        // to avoid stranding tall glyphs and short glyphs in wasteful shelves.
        let max_shelf_h = padded_h
            .saturating_add(padded_h / 2)
            .max(padded_h.saturating_add(4));
        let mut best_shelf: Option<(usize, u16)> = None;
        for (idx, shelf) in self.shelves.iter().enumerate() {
            if shelf.height >= padded_h
                && shelf.height <= max_shelf_h
                && shelf.cursor_x.saturating_add(padded_w) <= self.width
            {
                let waste = shelf.height - padded_h;
                if best_shelf.is_none_or(|(_, best_waste)| waste < best_waste) {
                    best_shelf = Some((idx, waste));
                }
            }
        }

        if let Some((idx, _)) = best_shelf {
            let shelf = &mut self.shelves[idx];
            let cell_x = shelf.cursor_x;
            let cell_y = shelf.y;
            shelf.cursor_x = cell_x + padded_w;
            return Some(GlyphCacheEntry {
                x: cell_x + self.gutter,
                y: cell_y + self.gutter,
                width_px,
                height_px,
            });
        }

        // Open a new shelf if vertical room remains.
        if self.next_shelf_y.saturating_add(padded_h) <= self.height {
            let cell_y = self.next_shelf_y;
            self.next_shelf_y = cell_y + padded_h;
            self.shelves.push(Shelf {
                y: cell_y,
                height: padded_h,
                cursor_x: padded_w,
            });
            return Some(GlyphCacheEntry {
                x: self.gutter,
                y: cell_y + self.gutter,
                width_px,
                height_px,
            });
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_reuses_hits_and_keeps_gutters_strictly_disjoint() {
        let mut atlas = GlyphCacheAtlas::new(512, 512);
        let initial_epoch = atlas.epoch();
        let mut rects = Vec::new();

        // Pack 300 mixed-size glyphs (typical terminal + UI + wide CJK sizes).
        for i in 1..=300u32 {
            let (w, h) = match i % 4 {
                0 => (14, 27),
                1 => (28, 27),
                2 => (10, 18),
                _ => (16, 30),
            };
            let key = GlyphCacheKey {
                slot: i,
                width_px: w,
                height_px: h,
            };
            let entry = atlas.get_or_insert(key).expect("fits in 512x512");
            assert_eq!(entry.width_px, w);
            assert_eq!(entry.height_px, h);
            // Re-inserting an existing key returns the exact same entry without a duplicate bake.
            assert_eq!(atlas.get_or_insert(key), Some(entry));
            assert_eq!(entry.pack_xy(), (entry.x as u32) | ((entry.y as u32) << 16));
            rects.push(entry);
        }

        assert_eq!(atlas.epoch(), initial_epoch, "300 glyphs fit without wrap");
        assert_eq!(atlas.len(), 300);

        let g = atlas.gutter();
        for (i, a) in rects.iter().enumerate() {
            assert!(a.x >= g && a.y >= g, "left/top gutter missing: {a:?}");
            assert!(
                a.x + a.width_px + g <= atlas.width() && a.y + a.height_px + g <= atlas.height(),
                "right/bottom gutter out of bounds: {a:?}"
            );
            let (ax0, ay0, ax1, ay1) = (
                a.x - g,
                a.y - g,
                a.x + a.width_px + g,
                a.y + a.height_px + g,
            );
            for b in &rects[i + 1..] {
                let (bx0, by0, bx1, by1) = (
                    b.x - g,
                    b.y - g,
                    b.x + b.width_px + g,
                    b.y + b.height_px + g,
                );
                let overlaps = ax0 < bx1 && ax1 > bx0 && ay0 < by1 && ay1 > by0;
                assert!(!overlaps, "padded tiles overlap: {a:?} vs {b:?}");
            }
        }

        let sync = atlas.take_bakes();
        assert!(sync.needs_clear);
        assert_eq!(sync.bakes.len(), 300);
        let second = atlas.take_bakes();
        assert!(!second.has_work());
    }

    #[test]
    fn full_atlas_wraps_cleanly_bumping_epoch_and_clearing_stale_bakes() {
        // Small 64x64 atlas: 14x27 + 2px gutter = 16x29 -> 4 cols x 2 rows = 8 glyphs max.
        let mut atlas = GlyphCacheAtlas::new(64, 64);
        let e0 = atlas.epoch();
        for slot in 1..=8u32 {
            let key = GlyphCacheKey {
                slot,
                width_px: 14,
                height_px: 27,
            };
            assert!(atlas.get_or_insert(key).is_some());
        }
        assert_eq!(atlas.epoch(), e0);
        let sync1 = atlas.take_bakes();
        assert!(sync1.needs_clear);
        assert_eq!(sync1.bakes.len(), 8);

        // 9th glyph overflows -> triggers wrap reset, bumps epoch, sets needs_clear.
        let k9 = GlyphCacheKey {
            slot: 9,
            width_px: 14,
            height_px: 27,
        };
        let e9 = atlas.get_or_insert(k9).expect("fits after wrap");
        assert_eq!(atlas.epoch(), e0 + 1);
        assert_eq!(atlas.len(), 1);
        assert_eq!(e9.x, 1);
        assert_eq!(e9.y, 1);
        let sync2 = atlas.take_bakes();
        assert!(sync2.needs_clear);
        assert_eq!(sync2.bakes.len(), 1);
        assert_eq!(sync2.bakes[0].key, k9);
    }

    #[test]
    fn rejects_blank_zero_and_oversized_glyphs_without_mutating_atlas() {
        let mut atlas = GlyphCacheAtlas::new(512, 512);
        let _ = atlas.take_bakes();
        let e0 = atlas.epoch();

        let bad_keys = [
            GlyphCacheKey {
                slot: 0,
                width_px: 14,
                height_px: 27,
            },
            GlyphCacheKey {
                slot: 1,
                width_px: 0,
                height_px: 27,
            },
            GlyphCacheKey {
                slot: 1,
                width_px: 14,
                height_px: 0,
            },
            GlyphCacheKey {
                slot: 1,
                width_px: CACHE_MAX_GLYPH_W + 1,
                height_px: 27,
            },
            GlyphCacheKey {
                slot: 1,
                width_px: 14,
                height_px: CACHE_MAX_GLYPH_H + 1,
            },
        ];
        for key in bad_keys {
            assert_eq!(atlas.get_or_insert(key), None, "expected None for {key:?}");
        }
        assert_eq!(atlas.epoch(), e0);
        assert!(atlas.is_empty());
        assert!(!atlas.take_bakes().has_work());
    }

    #[test]
    fn rejects_u16_overflow_without_clearing_existing_entries() {
        let mut atlas = GlyphCacheAtlas::with_caps(u16::MAX, u16::MAX, 1, u16::MAX, u16::MAX);
        let good = GlyphCacheKey {
            slot: 1,
            width_px: 10,
            height_px: 20,
        };
        assert!(atlas.get_or_insert(good).is_some());
        let _ = atlas.take_bakes();
        let e0 = atlas.epoch();

        let overflow_w = GlyphCacheKey {
            slot: 2,
            width_px: u16::MAX,
            height_px: 20,
        };
        assert!(!atlas.accepts(overflow_w));
        assert_eq!(atlas.get_or_insert(overflow_w), None);
        assert_eq!(
            atlas.epoch(),
            e0,
            "overflowing key must not wrap/clear the atlas"
        );
        assert_eq!(atlas.len(), 1);
        assert!(atlas.get(good).is_some());
    }

    #[test]
    fn fast_slot_tier_handles_multi_size_mru_huge_slot_and_clear() {
        let mut atlas = GlyphCacheAtlas::new(512, 512);
        let k_small = GlyphCacheKey {
            slot: 42,
            width_px: 10,
            height_px: 20,
        };
        let k_large = GlyphCacheKey {
            slot: 42,
            width_px: 16,
            height_px: 32,
        };
        let e_small = atlas.get_or_insert(k_small).expect("small fits");
        let e_large = atlas.get_or_insert(k_large).expect("large fits");
        assert_ne!(e_small, e_large);

        // Fast slot now holds k_large; looking up k_small hits secondary FxHashMap and promotes MRU.
        assert_eq!(atlas.get(k_small), Some(e_small));
        assert_eq!(atlas.get_or_insert(k_small), Some(e_small));
        assert_eq!(atlas.fast_by_slot[42], e_small);
        assert_eq!(atlas.get(k_large), Some(e_large));
        assert_eq!(atlas.get_or_insert(k_large), Some(e_large));
        assert_eq!(atlas.fast_by_slot[42], e_large);

        // Invalid width_px == 0 never falsely hits EMPTY_FAST_ENTRY.
        assert_eq!(
            atlas.get(GlyphCacheKey {
                slot: 1,
                width_px: 0,
                height_px: 0,
            }),
            None
        );

        // Huge slot above FAST_SLOT_CAP bypasses flat table without resizing fast_by_slot.
        let k_huge = GlyphCacheKey {
            slot: (FAST_SLOT_CAP as u32) + 999,
            width_px: 12,
            height_px: 24,
        };
        let e_huge = atlas.get_or_insert(k_huge).expect("huge slot fits");
        assert!(atlas.fast_by_slot.len() <= FAST_SLOT_CAP);
        assert_eq!(atlas.get(k_huge), Some(e_huge));
        assert_eq!(atlas.get_or_insert(k_huge), Some(e_huge));

        // Clear invalidates fast tier immediately.
        atlas.clear();
        assert!(atlas.fast_by_slot.is_empty());
        assert_eq!(atlas.get(k_small), None);
        assert_eq!(atlas.get(k_large), None);
        assert_eq!(atlas.get(k_huge), None);
    }
}
