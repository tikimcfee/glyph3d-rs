//! Host records → slots: the Derived transcode, 48 B `GlyphInstance` → 20 B
//! `DerivedSlot` (`glyph_field::transcode_host_slots` runs it into host
//! blocks), and the labels the device copy's buffers carry.

#[cfg(feature = "wgpu")]
use glyph_field::UploadLabels;
use glyph_field::{GlyphInstance, ItemParamsGpu, SlotRecord, Transcode};

use crate::derive::{GLYPH_ID_MAX, WRAP_MAX};
use crate::slot::{DerivedSlot, COLOR_OFFSET};

impl SlotRecord for DerivedSlot {
    const COLOR_OFFSET: u64 = COLOR_OFFSET;
}

/// The 48 B → 20 B transcode. A host record names its GROUP row; the item it
/// belongs to is `item_of_group[group]`.
pub struct DerivedTranscode<'a> {
    pub item_params: &'a [ItemParamsGpu],
    pub item_of_group: &'a [u32],
    /// The producer registered no item: its one zeroed padding record names
    /// none (`transcode_one`).
    pub no_items: bool,
}

impl Transcode for DerivedTranscode<'_> {
    type Slot = DerivedSlot;

    #[inline(always)]
    unsafe fn transcode(&self, src: &GlyphInstance, dst: *mut DerivedSlot) {
        // SAFETY: caller upholds `Transcode::transcode`'s contract that `dst` is valid for writes.
        unsafe {
            std::ptr::write(
                dst,
                transcode_one(src, self.item_params, self.item_of_group, self.no_items),
            );
        }
    }
}

#[cfg(feature = "wgpu")]
pub const LABELS: UploadLabels = UploadLabels {
    buffers: "derived glyph instances",
};

#[inline(always)]
fn transcode_one(
    inst: &GlyphInstance,
    item_params: &[ItemParamsGpu],
    item_of_group: &[u32],
    no_items: bool,
) -> DerivedSlot {
    let item_index = match item_of_group.get(inst.group_id as usize).copied() {
        Some(item) if item != glyph_field::NO_ITEM => item,
        _ if no_items => 0,
        _ => panic!(
            "a host record's group row {} names no single item",
            inst.group_id
        ),
    };
    let wrap_segment = if inst.flags != 0 {
        (inst.flags & 0xFFFF).min(WRAP_MAX)
    } else if let Some(item) = item_params.get(item_index as usize) {
        if item.z_step.abs() > 1e-6 {
            (((item.origin_z - inst.pos[2]) / item.z_step)
                .round()
                .max(0.0) as u32)
                .min(WRAP_MAX)
        } else {
            0
        }
    } else {
        0
    };

    let glyph_id = inst.glyph_id.min(GLYPH_ID_MAX);
    let x_page = match item_params.get(item_index as usize) {
        Some(item) if item.has_page() && item.page_cols > 0 => inst.col / item.page_cols as u32,
        _ => 0,
    };
    let row = crate::derive::pack_row(inst.row, x_page);
    let item_and_group = crate::derive::item_lane(item_index);

    DerivedSlot::with_item_and_group(
        inst.pos[0],
        row,
        glyph_id,
        wrap_segment,
        1,
        inst.color,
        item_and_group,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_field::ITEM_FLAG_HAS_PAGE;

    #[test]
    fn transcode_preserves_20bit_glyph_id_wrap_and_x_page() {
        let item = ItemParamsGpu {
            flags: ITEM_FLAG_HAS_PAGE,
            page_cols: 80,
            group: 3,
            ..ItemParamsGpu::default()
        };
        let inst = GlyphInstance {
            pos: [12.5, 0.0, 0.0],
            glyph_id: 100_005, // > u16::MAX
            row: 42,
            col: 170, // x_page = 2
            color: 0x8011_2233,
            group_id: 3,
            advance: 0.6,
            height: 1.0,
            flags: 333, // wrap_segment
            _pad: 0,
        };
        let item_of_group = [
            glyph_field::NO_ITEM,
            glyph_field::NO_ITEM,
            glyph_field::NO_ITEM,
            0,
        ];
        let slot = transcode_one(&inst, &[item], &item_of_group, false);
        assert_eq!(slot.x, 12.5);
        assert_eq!(crate::derive::row_of(slot.row), 42);
        assert_eq!(crate::derive::x_page_of(slot.row), 2);
        assert_eq!(slot.glyph_id(), 100_005);
        assert_eq!(slot.wrap_segment(), 333);
        assert_eq!(slot.span_cols(), 1);
        assert_eq!(slot.color, 0x8011_2233);
        assert_eq!(slot.item(), 0);
        assert_eq!(slot.override_idx(), 0);
    }
}
