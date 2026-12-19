//! The vertex stage's bit-lane packing and Y/Z derivation, transcribed in Rust
//! so CPU producers, overflow checks, and oracle tests agree bit-for-bit with
//! `glyph_field_derived.wgsl`.
//!
//! ## Lane Map in `DerivedSlot` (20 B)
//! - `w0`: `x: f32` (pen origin X; `ItemParamsGpu::origin_x` is added unconditionally)
//! - `w1`: `row: u32` — `row:24 | x_page:8` ([`pack_row`]; 16,777,215 rows, 255 column pages)
//! - `w2`: `glyph_and_wrap: u32` — `glyph_id:18 | wrap_segment:12 | span_cols_minus_1:2`
//!   ([`pack_glyph_and_wrap`]; **zero dual-meaning bits**: 262,143 glyph slots,
//!   4,095 WrapBack segments, 1..=4 cell-grid column span)
//! - `w3`: `color: u32` — packed sRGB RGBA8 (alpha byte scales `group_alpha`)
//! - `w4`: `item_and_group: u32` — `item:20 | override:12` ([`item_lane`] / [`override_lane`];
//!   1,048,575 items, 4,095 deduplicated group overrides)

use glyph_field::ItemParamsGpu;

// ── row / x_page lane (w1) ──────────────────────────────────────────────────

/// Bits of `w1` that hold the row index.
pub const ROW_BITS: u32 = 24;
/// Largest row a Derived slot can carry (`16_777_215`).
pub const ROW_MAX: u32 = (1 << ROW_BITS) - 1;
/// Largest column page a Derived slot can carry (`255`).
pub const X_PAGE_MAX: u32 = (1 << (32 - ROW_BITS)) - 1;

/// Pack a row and its column page into `w1`.
#[inline(always)]
pub fn pack_row(row: u32, x_page: u32) -> u32 {
    debug_assert!(row <= ROW_MAX, "Derived row {row} exceeds {ROW_MAX}");
    debug_assert!(
        x_page <= X_PAGE_MAX,
        "Derived column page {x_page} exceeds {X_PAGE_MAX}"
    );
    row.min(ROW_MAX) | (x_page.min(X_PAGE_MAX) << ROW_BITS)
}

/// The row half of a packed row lane.
#[inline(always)]
pub fn row_of(lane: u32) -> u32 {
    lane & ROW_MAX
}

/// The column-page half of a packed row lane.
#[inline(always)]
pub fn x_page_of(lane: u32) -> u32 {
    lane >> ROW_BITS
}

// ── glyph_id / wrap_segment / span_cols lane (w2) ───────────────────────────

/// Bits of `w2` that hold the atlas glyph slot ID.
pub const GLYPH_ID_BITS: u32 = 18;
/// Largest glyph slot ID a Derived slot can carry (`262_143`).
pub const GLYPH_ID_MAX: u32 = (1 << GLYPH_ID_BITS) - 1;

/// Bits of `w2` that hold the WrapBack depth-fan wrap segment.
pub const WRAP_BITS: u32 = 12;
/// Bit shift of `wrap_segment` inside `w2`.
pub const WRAP_SHIFT: u32 = GLYPH_ID_BITS;
/// Largest WrapBack segment a Derived slot can carry (`4_095`).
pub const WRAP_MAX: u32 = (1 << WRAP_BITS) - 1;

/// Bit shift of `span_cols - 1` inside `w2` (2 bits, encoding `1..=4` cells).
pub const SPAN_SHIFT: u32 = GLYPH_ID_BITS + WRAP_BITS;
/// Smallest cell span encoded in `w2`.
pub const SPAN_MIN: u32 = 1;
/// Largest cell span encoded in `w2`.
pub const SPAN_MAX: u32 = 4;

/// Pack `(glyph_id, wrap_segment, span_cols)` into `w2` with zero dual-meaning bits.
///
/// `span_cols` is clamped to `1..=4` (stored as `span_cols - 1`, so `0` bits = 1 col).
#[inline(always)]
pub fn pack_glyph_and_wrap(glyph_id: u32, wrap_segment: u32, span_cols: u32) -> u32 {
    debug_assert!(
        glyph_id <= GLYPH_ID_MAX,
        "Derived glyph_id {glyph_id} exceeds {GLYPH_ID_MAX}"
    );
    debug_assert!(
        wrap_segment <= WRAP_MAX,
        "Derived wrap_segment {wrap_segment} exceeds {WRAP_MAX}"
    );
    debug_assert!(
        (SPAN_MIN..=SPAN_MAX).contains(&span_cols),
        "Derived span_cols {span_cols} outside {SPAN_MIN}..={SPAN_MAX}"
    );
    let g = glyph_id.min(GLYPH_ID_MAX);
    let w = wrap_segment.min(WRAP_MAX);
    let s = span_cols.clamp(SPAN_MIN, SPAN_MAX) - 1;
    g | (w << WRAP_SHIFT) | (s << SPAN_SHIFT)
}

/// Extract the 18-bit `glyph_id` from `w2`.
#[inline(always)]
pub fn glyph_id_of(lane: u32) -> u32 {
    lane & GLYPH_ID_MAX
}

/// Extract the 12-bit `wrap_segment` (`0..=4095`) from `w2`.
#[inline(always)]
pub fn wrap_segment_of(lane: u32) -> u32 {
    (lane >> WRAP_SHIFT) & WRAP_MAX
}

/// Extract the cell column span (`1..=4`) from `w2`.
#[inline(always)]
pub fn span_cols_of(lane: u32) -> u32 {
    ((lane >> SPAN_SHIFT) & 0x3) + 1
}

// ── item / group-override lane (w4) ─────────────────────────────────────────

/// Bits of `w4` that hold the item index.
pub const ITEM_BITS: u32 = 20;
/// Largest item index a Derived slot can carry (`1_048_575`).
pub const ITEM_MAX: u32 = (1 << ITEM_BITS) - 1;
/// Largest override index a Derived slot can carry (`4_095`; `0` means none).
pub const OVERRIDE_MAX: u32 = (1 << (32 - ITEM_BITS)) - 1;

/// The lane of a glyph in `item` with no group override.
#[inline(always)]
pub fn item_lane(item: u32) -> u32 {
    debug_assert!(item <= ITEM_MAX, "Derived item {item} exceeds {ITEM_MAX}");
    item.min(ITEM_MAX)
}

/// The lane of a glyph in `item` whose group is override `override_idx` (`1..=OVERRIDE_MAX`).
#[inline(always)]
pub fn override_lane(item: u32, override_idx: u32) -> u32 {
    debug_assert!(
        override_idx <= OVERRIDE_MAX,
        "Derived override {override_idx} exceeds {OVERRIDE_MAX}"
    );
    item_lane(item) | (override_idx.min(OVERRIDE_MAX) << ITEM_BITS)
}

/// The item half of `w4`.
#[inline(always)]
pub fn item_of(lane: u32) -> u32 {
    lane & ITEM_MAX
}

/// The override half of `w4` (`0` = none).
#[inline(always)]
pub fn override_of(lane: u32) -> u32 {
    lane >> ITEM_BITS
}

/// The group the vertex stage draws a slot with: its item's group, unless
/// `w4` names an override (`overrides[0]` unused).
pub fn resolve_group(lane: u32, item_groups: &[u32], overrides: &[u32]) -> u32 {
    let ov = override_of(lane);
    if ov != 0 {
        overrides[ov as usize]
    } else {
        item_groups[item_of(lane) as usize]
    }
}

/// `derive_yz` as the shader computes it, over the packed row lane: the
/// cell's local y and z. Every `fma` is the shader's own, in its order.
pub fn derive_yz(row_lane: u32, wrap_segment: u32, item: &ItemParamsGpu) -> [f32; 2] {
    let row = row_of(row_lane);
    let x_page = x_page_of(row_lane);
    let depth_steps = -(wrap_segment as f32);
    let z_tail = depth_steps.mul_add(item.z_step_lo, item.origin_z);
    let z_stepped = depth_steps.mul_add(item.z_step, z_tail);
    if item.has_page() {
        let screen_row = row as i32 - item.scroll_rows;
        let mut y_page = 0i32;
        if item.page_rows > 0 && screen_row >= item.page_rows {
            y_page = screen_row / item.page_rows;
        }
        let pages_wide = item.pages_wide.max(1);
        let band = y_page / pages_wide;
        let row_in_page = (screen_row - y_page * item.page_rows) as f32;
        let y_tail = (-row_in_page).mul_add(item.line_height_lo, item.origin_y);
        let y_row_folded = (-row_in_page).mul_add(item.line_height, y_tail);
        let y = (-(band as f32)).mul_add(item.band_stride_y, y_row_folded);
        let z_banded = (band as f32).mul_add(item.depth_per_band, z_stepped);
        let z = (x_page as f32).mul_add(item.depth_per_col, z_banded);
        [y, z]
    } else {
        let screen_row = (row as i32 - item.scroll_rows) as f32;
        let y_tail = (-screen_row).mul_add(item.line_height_lo, item.origin_y);
        let y = (-screen_row).mul_add(item.line_height, y_tail);
        [y, z_stepped]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_lane_packs_and_unpacks() {
        for (row, xp) in [
            (0u32, 0u32),
            (1, 0),
            (0, 1),
            (123_456, 7),
            (ROW_MAX, X_PAGE_MAX),
        ] {
            let lane = pack_row(row, xp);
            assert_eq!(row_of(lane), row);
            assert_eq!(x_page_of(lane), xp);
        }
        assert_eq!(pack_row(42, 0), 42);
    }

    #[test]
    fn glyph_wrap_span_lane_has_zero_overlap() {
        for g in [0u32, 1, 65_535, 70_000, GLYPH_ID_MAX] {
            for w in [0u32, 1, 512, 2_499, WRAP_MAX] {
                for s in SPAN_MIN..=SPAN_MAX {
                    let packed = pack_glyph_and_wrap(g, w, s);
                    assert_eq!(glyph_id_of(packed), g);
                    assert_eq!(wrap_segment_of(packed), w);
                    assert_eq!(span_cols_of(packed), s);
                }
            }
        }
        // Default narrow 1-col non-wrapped glyph packs cleanly as the bare glyph_id.
        assert_eq!(pack_glyph_and_wrap(42, 0, 1), 42);
    }

    #[test]
    fn group_lane_resolves_to_the_item_or_its_override() {
        let item_groups = [0u32, 1, 2, 3];
        let overrides = [u32::MAX, 7, 9];
        for item in 0..4u32 {
            assert_eq!(item_lane(item), item);
            assert_eq!(
                resolve_group(item_lane(item), &item_groups, &overrides),
                item
            );
            assert_eq!(
                resolve_group(override_lane(item, 1), &item_groups, &overrides),
                7
            );
            assert_eq!(
                resolve_group(override_lane(item, 2), &item_groups, &overrides),
                9
            );
            assert_eq!(item_of(override_lane(item, 2)), item);
            assert_eq!(override_of(override_lane(item, 2)), 2);
        }
        assert_eq!(item_of(override_lane(ITEM_MAX, OVERRIDE_MAX)), ITEM_MAX);
        assert_eq!(
            override_of(override_lane(ITEM_MAX, OVERRIDE_MAX)),
            OVERRIDE_MAX
        );
    }

    #[test]
    fn wgsl_resolves_all_lanes_and_group_overrides() {
        let wgsl = crate::GLYPH_FIELD_DERIVED_WGSL;
        assert!(wgsl.contains("let item_idx = inst.item_and_group & 0xFFFFFu;"));
        assert!(wgsl.contains("let override_idx = inst.item_and_group >> 20u;"));
        assert!(wgsl.contains("var group_id = item.group;"));
        assert!(wgsl.contains("group_id = group_overrides[override_idx];"));
        assert!(wgsl.contains("let glyph_id = inst.glyph_and_wrap & 0x3FFFFu;"));
        assert!(wgsl.contains("let wrap_segment = (inst.glyph_and_wrap >> 18u) & 0xFFFu;"));
        assert!(wgsl.contains("let span_cols = ((inst.glyph_and_wrap >> 30u) & 0x3u) + 1u;"));
        assert!(
            wgsl.contains("@group(2) @binding(2) var<storage, read> group_overrides: array<u32>;")
        );
    }

    #[test]
    fn wgsl_derive_yz_carries_the_column_page_term() {
        let wgsl = crate::GLYPH_FIELD_DERIVED_WGSL;
        assert!(wgsl.contains("let x_page = row_lane >> 24u;"));
        assert!(wgsl.contains("fma(f32(x_page), item.depth_per_col, z_banded)"));
        assert!(wgsl.contains("let row = row_lane & 0xFFFFFFu;"));
    }
}
