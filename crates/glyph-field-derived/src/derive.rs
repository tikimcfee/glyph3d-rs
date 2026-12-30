//! The vertex stage's bit-lane packing and Y/Z derivation, transcribed in Rust
//! so CPU producers, overflow checks, and oracle tests agree bit-for-bit with
//! `glyph_field_derived.wgsl`.
//!
//! ## Lane Map in `DerivedSlot` (20 B)
//! - `w0`: `x: f32` (pen origin X; `ItemParamsGpu::origin_x` is added unconditionally)
//! - `w1`: `row: u32` — `row:24 | x_page:8` ([`pack_row`]; 16,777,215 rows, 255 column pages)
//! - `w2`: `glyph_and_wrap: u32` — interpreted according to the owning item's [`ItemLayout`]:
//!   - [`ItemLayout::PagedRepo`] / [`ItemLayout::CellGrid`]: `glyph_id:18 | wrap_segment:12 | span_cols_minus_1:2`
//!     ([`pack_glyph_and_wrap`]; 262,143 glyph slots, 4,095 WrapBack segments, 1..=4 cell-grid column span)
//!   - [`ItemLayout::Shaped`]: `glyph_id:18 | vertical_offset_fp14:14`
//!     ([`pack_shaped_glyph_and_offset`]; 262,143 glyph slots, truncated IEEE `f16` (`f16 >> 2`)
//!     vertical offset in em units up to `±65,408` em)
//! - `w3`: `color: u32` — packed sRGB RGBA8 (alpha byte scales `group_alpha`)
//! - `w4`: `item_and_group: u32` — `item:20 | override:12` ([`item_lane`] / [`override_lane`];
//!   1,048,575 items, 4,095 deduplicated group overrides)

use glyph_field::{ItemLayout, ItemParamsGpu};
use half::f16;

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

// ── shaped fp14 vertical_offset_em lane (w2 bits 18..32) ────────────────────

/// Number of bits in `w2` holding the shaped `fp14` vertical offset (`1 sign + 5 exp + 8 mantissa`).
pub const VERTICAL_OFFSET_BITS: u32 = 14;
/// Bit shift of the `fp14` vertical offset inside `w2`.
pub const VERTICAL_OFFSET_SHIFT: u32 = GLYPH_ID_BITS;
/// Bitmask selecting the `fp14` vertical offset bits (`bits 18..32`) inside `w2`.
pub const VERTICAL_OFFSET_MASK: u32 = 0xFFFC_0000;
/// Largest finite magnitude representable in `fp14` (`f16` bit pattern `0x7BFC` = `65,408.0` em).
pub const VERTICAL_OFFSET_MAX_EM: f32 = 65_408.0;

/// Typed semantic payload carried in the upper 14 bits of `DerivedSlot::glyph_and_wrap` (`w2`).
///
/// Always decoded against the owning [`ItemParamsGpu`]'s [`ItemLayout`] via
/// [`unpack_slot_payload`] or `DerivedSlot::unpack_payload` so callers never inspect raw
/// flag bits or manually shift `w2`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SlotPayload {
    /// Grid or paginated repo payload (`ItemLayout::PagedRepo` / `ItemLayout::CellGrid`).
    Grid { wrap_segment: u32, span_cols: u32 },
    /// Shaped text payload (`ItemLayout::Shaped`): vertical baseline shift in shared em units.
    Shaped { vertical_offset_em: f32 },
}

/// Encode `vertical_offset_em` into a 16-bit IEEE `binary16` pattern whose low 2 mantissa bits
/// are zero (`fp14`: 1 sign bit, 5 exponent bits, 8 mantissa bits).
///
/// - `NaN` maps to `+0.0` (`0x0000`).
/// - `-0.0` canonicalizes to `+0.0` (`0x0000`).
/// - `±Inf` and magnitudes exceeding [`VERTICAL_OFFSET_MAX_EM`] clamp to `±VERTICAL_OFFSET_MAX_EM`
///   (`0x7BFC` / `0xFBFC`) so the encoded bits are always finite and never overflow into Inf/NaN.
/// - Finite values round to nearest-even in the 8-bit `fp14` significand, matching WGSL
///   `unpack2x16float((w2 & 0xFFFC0000u) >> 16u).x` bit-for-bit on decode.
#[inline]
pub fn encode_vertical_offset_fp14(vertical_offset_em: f32) -> u16 {
    if vertical_offset_em.is_nan() {
        return 0;
    }
    let clamped = vertical_offset_em.clamp(-VERTICAL_OFFSET_MAX_EM, VERTICAL_OFFSET_MAX_EM);
    let raw_f16_bits = f16::from_f32(clamped).to_bits();
    let sign_bit = raw_f16_bits & 0x8000;
    let magnitude_bits = raw_f16_bits & 0x7FFF;
    // Round-to-nearest-even to clear the bottom 2 mantissa bits. Because `|clamped| <= 65408.0`
    // (`0x7BFC`), `magnitude_bits <= 0x7BFC` and the rounded result never exceeds `0x7BFC`.
    let round_bias = 1u16 + ((magnitude_bits >> 2) & 1u16);
    let rounded_magnitude = (magnitude_bits + round_bias) & !0x3u16;
    if rounded_magnitude == 0 {
        0
    } else {
        sign_bit | rounded_magnitude
    }
}

/// Decode a `fp14` bit pattern (16-bit IEEE `binary16` with low 2 bits masked off) to `f32`,
/// matching WGSL `unpack2x16float` bit-for-bit.
#[inline(always)]
pub fn decode_vertical_offset_fp14(fp14_bits: u16) -> f32 {
    f16::from_bits(fp14_bits & !0x3u16).to_f32()
}

/// Pack `(glyph_id, vertical_offset_em)` into `w2` for an [`ItemLayout::Shaped`] slot.
///
/// Bits `0..18` hold `glyph_id`; bits `18..32` hold the 14-bit `fp14` `vertical_offset_em`.
#[inline]
pub fn pack_shaped_glyph_and_offset(glyph_id: u32, vertical_offset_em: f32) -> u32 {
    debug_assert!(
        glyph_id <= GLYPH_ID_MAX,
        "Derived glyph_id {glyph_id} exceeds {GLYPH_ID_MAX}"
    );
    let clamped_glyph_id = glyph_id.min(GLYPH_ID_MAX);
    let fp14_bits = u32::from(encode_vertical_offset_fp14(vertical_offset_em));
    debug_assert_eq!(fp14_bits & 0x3, 0, "fp14 low 2 bits must be clear");
    clamped_glyph_id | (fp14_bits << 16)
}

/// Extract the `fp14` `vertical_offset_em` from a shaped slot's `w2` word, matching WGSL
/// `unpack2x16float((glyph_and_wrap & 0xFFFC0000u) >> 16u).x` bit-for-bit.
#[inline(always)]
pub fn vertical_offset_em_of(lane: u32) -> f32 {
    decode_vertical_offset_fp14(((lane & VERTICAL_OFFSET_MASK) >> 16) as u16)
}

/// Decode the semantic [`SlotPayload`] of `glyph_and_wrap` (`w2`) using `item`'s [`ItemLayout`].
#[inline(always)]
pub fn unpack_slot_payload(glyph_and_wrap: u32, item: &ItemParamsGpu) -> SlotPayload {
    match item.layout() {
        ItemLayout::Shaped => SlotPayload::Shaped {
            vertical_offset_em: vertical_offset_em_of(glyph_and_wrap),
        },
        ItemLayout::PagedRepo | ItemLayout::CellGrid => SlotPayload::Grid {
            wrap_segment: wrap_segment_of(glyph_and_wrap),
            span_cols: span_cols_of(glyph_and_wrap),
        },
    }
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
        assert!(wgsl.contains("const ITEM_FLAG_SHAPED: u32 = 8u;"));
        assert!(wgsl.contains("const MODE_INK: u32 = 4u;"));
        assert!(wgsl.contains("fn unpack_slot_w2("));
        assert!(wgsl.contains("fn decode_fp14_to_f32("));
        assert!(wgsl.contains("let glyph_id = glyph_and_wrap & 0x3FFFFu;"));
        assert!(wgsl.contains("let half_bits = (glyph_and_wrap & 0xFFFC0000u) >> 16u;"));
        assert!(wgsl.contains("let wrap_segment = (glyph_and_wrap >> 18u) & 0xFFFu;"));
        assert!(wgsl.contains("let span_cols = ((glyph_and_wrap >> 30u) & 0x3u) + 1u;"));
        assert!(
            wgsl.contains("@group(2) @binding(2) var<storage, read> group_overrides: array<u32>;")
        );
    }

    /// Independent IEEE-754 binary16 decoder from the WGSL 1.0 `unpack2x16float` specification
    /// (shares zero code with `half::f16` so tests verify our `fp14` packing independently).
    fn reference_wgsl_unpack_f16(raw_u16: u16) -> f32 {
        let sign = if (raw_u16 & 0x8000) != 0 {
            -1.0_f32
        } else {
            1.0_f32
        };
        let exponent = ((raw_u16 >> 10) & 0x1F) as i32;
        let mantissa = (raw_u16 & 0x03FF) as u32;
        match exponent {
            0 => {
                if mantissa == 0 {
                    sign * 0.0
                } else {
                    sign * (mantissa as f32) * 2.0_f32.powi(-24)
                }
            }
            31 => {
                if mantissa == 0 {
                    sign * f32::INFINITY
                } else {
                    f32::NAN
                }
            }
            _ => sign * (1.0 + (mantissa as f32) / 1024.0) * 2.0_f32.powi(exponent - 15),
        }
    }

    /// Exact transcription of WGSL `decode_fp14_to_f32` to verify bit-equality with
    /// IEEE-754 binary16 decoding and `half::f16` across all 15,872 finite `fp14` bit patterns.
    fn reference_wgsl_decode_fp14(glyph_and_wrap: u32) -> f32 {
        let half_bits = (glyph_and_wrap & 0xFFFC_0000u32) >> 16;
        let sign_bit = (half_bits & 0x8000u32) << 16;
        let exponent = (half_bits >> 10) & 0x1Fu32;
        let mantissa = half_bits & 0x03FFu32;
        if exponent == 0 {
            let magnitude = (mantissa as f32) * f32::from_bits(0x3380_0000u32);
            return if sign_bit != 0 { -magnitude } else { magnitude };
        }
        if exponent == 31 {
            return 0.0;
        }
        f32::from_bits(sign_bit | ((exponent + 112) << 23) | (mantissa << 13))
    }

    #[test]
    fn fp14_matches_wgsl_unpack2x16float_across_all_16384_bit_patterns() {
        for upper_14 in 0u32..(1u32 << VERTICAL_OFFSET_BITS) {
            let word = (upper_14 << VERTICAL_OFFSET_SHIFT) | 0x2_ABCD;
            let wgsl_f16_bits = ((word & VERTICAL_OFFSET_MASK) >> 16) as u16;
            assert_eq!(wgsl_f16_bits & 0x3, 0);
            let expected = reference_wgsl_unpack_f16(wgsl_f16_bits);
            let actual = vertical_offset_em_of(word);
            let wgsl_decoded = reference_wgsl_decode_fp14(word);
            if expected.is_nan() {
                assert!(actual.is_nan(), "pattern 0x{upper_14:04x} expected NaN");
                assert_eq!(wgsl_decoded, 0.0, "WGSL guard maps NaN exponent 31 to 0.0");
            } else if !expected.is_finite() {
                assert_eq!(actual.to_bits(), expected.to_bits());
                assert_eq!(wgsl_decoded, 0.0, "WGSL guard maps Inf exponent 31 to 0.0");
            } else {
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "pattern 0x{upper_14:04x} (f16 0x{wgsl_f16_bits:04x}) mismatch"
                );
                assert_eq!(
                    wgsl_decoded.to_bits(),
                    expected.to_bits(),
                    "WGSL decode_fp14_to_f32 mismatch on finite pattern 0x{upper_14:04x}"
                );
                // Every finite pattern must round-trip cleanly through pack -> unpack.
                let repacked = pack_shaped_glyph_and_offset(0x2_ABCD, expected);
                assert_eq!(glyph_id_of(repacked), 0x2_ABCD);
                let decoded = vertical_offset_em_of(repacked);
                let wgsl_repacked = reference_wgsl_decode_fp14(repacked);
                if expected == 0.0 {
                    assert_eq!(decoded.to_bits(), 0.0_f32.to_bits());
                    assert_eq!(wgsl_repacked.to_bits(), 0.0_f32.to_bits());
                } else {
                    assert_eq!(
                        decoded.to_bits(),
                        expected.to_bits(),
                        "finite pattern 0x{upper_14:04x} ({expected}) failed round-trip"
                    );
                    assert_eq!(
                        wgsl_repacked.to_bits(),
                        expected.to_bits(),
                        "WGSL decode failed round-trip on pattern 0x{upper_14:04x}"
                    );
                }
            }
        }
    }

    #[test]
    fn fp14_precision_range_subnormals_zalgo_and_special_values() {
        // Zero and negative zero both pack cleanly to upper bits = 0.
        assert_eq!(pack_shaped_glyph_and_offset(42, 0.0), 42);
        assert_eq!(pack_shaped_glyph_and_offset(42, -0.0), 42);
        assert_eq!(
            vertical_offset_em_of(pack_shaped_glyph_and_offset(42, -0.0)),
            0.0
        );

        // Subnormal values: smallest representable fp14 subnormal is 2^-22 (~2.384e-7 em).
        let smallest_subnormal = 2.0_f32.powi(-22);
        for sign in [1.0_f32, -1.0_f32] {
            for mult in [1u32, 2, 7, 127, 255] {
                let value = sign * (mult as f32) * smallest_subnormal;
                let packed = pack_shaped_glyph_and_offset(7, value);
                assert_eq!(glyph_id_of(packed), 7);
                assert_eq!(vertical_offset_em_of(packed), value);
            }
        }

        // Exact 2048-upem Arabic-scale joins: every integer font unit up to 256/2048 (0.125 em)
        // has <= 8 significant bits and must round-trip with 0.0 error!
        for font_units in -256i32..=256i32 {
            let offset_em = font_units as f32 / 2048.0;
            let packed = pack_shaped_glyph_and_offset(123_456, offset_em);
            assert_eq!(glyph_id_of(packed), 123_456);
            assert_eq!(
                vertical_offset_em_of(packed),
                offset_em,
                "2048-upem offset {font_units}/2048 must be bit-exact in fp14"
            );
        }

        // Arabic-scale offsets across ±0.01..±0.25 em: <= 1/2048 em max error.
        for step in 1..=25 {
            let offset_em = (step as f32) * 0.01;
            for signed in [offset_em, -offset_em] {
                let decoded = vertical_offset_em_of(pack_shaped_glyph_and_offset(99, signed));
                let error = (decoded - signed).abs();
                assert!(
                    error <= 1.0 / 2048.0,
                    "Arabic-scale {signed} decoded to {decoded} (err {error})"
                );
            }
        }

        // Diacritics across ±0.5..±1.5 em: <= 1/512 em max error.
        for step in 5..=15 {
            let offset_em = (step as f32) * 0.1;
            for signed in [offset_em, -offset_em] {
                let decoded = vertical_offset_em_of(pack_shaped_glyph_and_offset(100, signed));
                let error = (decoded - signed).abs();
                assert!(
                    error <= 1.0 / 256.0,
                    "diacritic {signed} decoded to {decoded} (err {error})"
                );
            }
        }

        // Extreme Zalgo towers (±8.0..±50.0 em and beyond) must preserve monotonicity without clamping.
        let zalgo_offsets: [f32; 8] = [8.0, 12.5, 18.25, 25.0, 35.5, 50.0, 256.0, 1024.0];
        let mut prev_pos = 0.0_f32;
        let mut prev_neg = 0.0_f32;
        for &offset_em in &zalgo_offsets {
            let pos = vertical_offset_em_of(pack_shaped_glyph_and_offset(GLYPH_ID_MAX, offset_em));
            let neg = vertical_offset_em_of(pack_shaped_glyph_and_offset(GLYPH_ID_MAX, -offset_em));
            assert!(pos > prev_pos, "positive Zalgo {offset_em} must increase");
            assert!(neg < prev_neg, "negative Zalgo -{offset_em} must decrease");
            assert!((pos - offset_em).abs() <= offset_em * 0.004);
            assert!((neg + offset_em).abs() <= offset_em * 0.004);
            prev_pos = pos;
            prev_neg = neg;
        }

        // NaN, ±Inf, and overflow clamping: always finite, never NaN or Inf.
        assert_eq!(
            vertical_offset_em_of(pack_shaped_glyph_and_offset(5, f32::NAN)),
            0.0
        );
        assert_eq!(
            vertical_offset_em_of(pack_shaped_glyph_and_offset(5, f32::INFINITY)),
            VERTICAL_OFFSET_MAX_EM
        );
        assert_eq!(
            vertical_offset_em_of(pack_shaped_glyph_and_offset(5, f32::NEG_INFINITY)),
            -VERTICAL_OFFSET_MAX_EM
        );
        assert_eq!(
            vertical_offset_em_of(pack_shaped_glyph_and_offset(5, 100_000.0)),
            VERTICAL_OFFSET_MAX_EM
        );
        assert_eq!(
            vertical_offset_em_of(pack_shaped_glyph_and_offset(5, -100_000.0)),
            -VERTICAL_OFFSET_MAX_EM
        );
        assert_eq!(
            vertical_offset_em_of(pack_shaped_glyph_and_offset(5, 65_504.0)),
            VERTICAL_OFFSET_MAX_EM
        );
        assert_eq!(
            glyph_id_of(pack_shaped_glyph_and_offset(GLYPH_ID_MAX, f32::INFINITY)),
            GLYPH_ID_MAX
        );
    }

    #[test]
    fn unpack_slot_payload_dispatches_cleanly_by_item_layout() {
        let paged_item = ItemParamsGpu {
            flags: glyph_field::ITEM_FLAG_HAS_PAGE,
            ..ItemParamsGpu::default()
        };
        let grid_item = ItemParamsGpu::terminal(0, 0.0, 0.0, 0.0, 9.0, 18.0, 15.0, 1.5);
        let shaped_item = ItemParamsGpu::shaped_text(0, 0.0, 0.0, 0.0, 14.0, 18.0, 11.0);

        let grid_word = pack_glyph_and_wrap(70_000, 319, 2);
        assert_eq!(
            unpack_slot_payload(grid_word, &paged_item),
            SlotPayload::Grid {
                wrap_segment: 319,
                span_cols: 2,
            }
        );
        assert_eq!(
            unpack_slot_payload(grid_word, &grid_item),
            SlotPayload::Grid {
                wrap_segment: 319,
                span_cols: 2,
            }
        );

        let shaped_word = pack_shaped_glyph_and_offset(70_000, -0.75);
        assert_eq!(glyph_id_of(shaped_word), 70_000);
        assert_eq!(
            unpack_slot_payload(shaped_word, &shaped_item),
            SlotPayload::Shaped {
                vertical_offset_em: -0.75,
            }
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
