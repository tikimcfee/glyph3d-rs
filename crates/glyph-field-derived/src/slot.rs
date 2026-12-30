//! The Derived field's slot format: 20 B per glyph.
//!
//! Layout:
//!   w0 (offset 0):  `x: f32` (pen origin X; `ItemParamsGpu::origin_x` adds unconditionally)
//!   w1 (offset 4):  `row: u32` (`row:24 | x_page:8`)
//!   w2 (offset 8):  `glyph_and_wrap: u32` — `glyph_id:18 | payload:14` (either
//!                   `wrap_segment:12 | span_cols_minus_1:2` for grid/repo items or
//!                   `vertical_offset_fp14:14` for shaped items; decoded via [`DerivedSlot::unpack_payload`])
//!   w3 (offset 12): `color: u32` (packed sRGB RGBA8; alpha scales `group_alpha`)
//!   w4 (offset 16): `item_and_group: u32` (`item:20 | override:12`)

use bytemuck::{Pod, Zeroable};
use glyph_field::ItemParamsGpu;

use crate::derive::{
    glyph_id_of, item_lane, item_of, override_of, pack_glyph_and_wrap,
    pack_shaped_glyph_and_offset, span_cols_of, unpack_slot_payload, wrap_segment_of, SlotPayload,
};

/// The compact 20 B slot record shared by desktop `@group(2)` storage buffers
/// and the GLES 3.1 `VertexStepMode::Instance` vertex buffer.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable, encase::ShaderType)]
pub struct DerivedSlot {
    pub x: f32,
    pub row: u32,
    pub glyph_and_wrap: u32,
    pub color: u32,
    pub item_and_group: u32,
}

impl DerivedSlot {
    /// Blank slot (`glyph_id == 0`), vertex-culled cleanly to outside NDC.
    #[inline(always)]
    pub const fn blank() -> Self {
        Self {
            x: 0.0,
            row: 0,
            glyph_and_wrap: 0,
            color: 0,
            item_and_group: 0,
        }
    }

    /// Construct a repo / library / 1-column slot with `wrap_segment` and `span_cols = 1`.
    #[inline(always)]
    pub fn new(
        x: f32,
        row: u32,
        glyph_id: u32,
        wrap_segment: u32,
        color: u32,
        item_idx: u32,
    ) -> Self {
        Self {
            x,
            row,
            glyph_and_wrap: pack_glyph_and_wrap(glyph_id, wrap_segment, 1),
            color,
            item_and_group: item_lane(item_idx),
        }
    }

    /// Construct a terminal cell-grid or UI text slot (`wrap_segment = 0`, `span_cols` in `1..=4`).
    #[inline(always)]
    pub fn cell(
        x: f32,
        row: u32,
        glyph_id: u32,
        span_cols: u32,
        color: u32,
        item_idx: u32,
    ) -> Self {
        Self {
            x,
            row,
            glyph_and_wrap: pack_glyph_and_wrap(glyph_id, 0, span_cols),
            color,
            item_and_group: item_lane(item_idx),
        }
    }

    /// Construct a slot with explicit `(glyph_id, wrap_segment, span_cols)` and
    /// pre-packed `item_and_group` lane.
    #[inline(always)]
    pub fn with_item_and_group(
        x: f32,
        row: u32,
        glyph_id: u32,
        wrap_segment: u32,
        span_cols: u32,
        color: u32,
        item_and_group: u32,
    ) -> Self {
        Self {
            x,
            row,
            glyph_and_wrap: pack_glyph_and_wrap(glyph_id, wrap_segment, span_cols),
            color,
            item_and_group,
        }
    }

    /// Construct a shaped text slot carrying an 18-bit `glyph_id` (`MODE_INK` or `MODE_BITMAP`)
    /// and a `fp14`-encoded `vertical_offset_em` relative to the row baseline.
    ///
    /// Must be paired with an [`ItemParamsGpu::shaped_text`] row (`ITEM_FLAG_SHAPED`).
    #[inline(always)]
    pub fn shaped(
        x: f32,
        row: u32,
        glyph_id: u32,
        vertical_offset_em: f32,
        color: u32,
        item_index: u32,
    ) -> Self {
        Self {
            x,
            row,
            glyph_and_wrap: pack_shaped_glyph_and_offset(glyph_id, vertical_offset_em),
            color,
            item_and_group: item_lane(item_index),
        }
    }

    /// Construct a shaped text slot with a pre-packed `item_and_group` lane (supporting
    /// per-slot group overrides on shaped runs).
    #[inline(always)]
    pub fn shaped_with_item_and_group(
        x: f32,
        row: u32,
        glyph_id: u32,
        vertical_offset_em: f32,
        color: u32,
        item_and_group: u32,
    ) -> Self {
        Self {
            x,
            row,
            glyph_and_wrap: pack_shaped_glyph_and_offset(glyph_id, vertical_offset_em),
            color,
            item_and_group,
        }
    }

    /// Decode the semantic payload carried in the upper 14 bits of `w2` (`glyph_and_wrap`)
    /// according to the owning `item`'s [`glyph_field::ItemLayout`].
    #[inline(always)]
    pub fn unpack_payload(&self, item: &ItemParamsGpu) -> SlotPayload {
        unpack_slot_payload(self.glyph_and_wrap, item)
    }

    /// 18-bit atlas glyph slot ID (`0` = blank).
    #[inline(always)]
    pub fn glyph_id(&self) -> u32 {
        glyph_id_of(self.glyph_and_wrap)
    }

    /// 12-bit WrapBack depth-fan segment (`0..=4095`).
    #[inline(always)]
    pub fn wrap_segment(&self) -> u32 {
        wrap_segment_of(self.glyph_and_wrap)
    }

    /// Cell-grid column span (`1..=4`).
    #[inline(always)]
    pub fn span_cols(&self) -> u32 {
        span_cols_of(self.glyph_and_wrap)
    }

    /// 20-bit item table index.
    #[inline(always)]
    pub fn item(&self) -> u32 {
        item_of(self.item_and_group)
    }

    /// 12-bit group override index (`0` = use `item_table[item].group`).
    #[inline(always)]
    pub fn override_idx(&self) -> u32 {
        override_of(self.item_and_group)
    }

    /// Raw packed `item_and_group` lane.
    #[inline(always)]
    pub fn group_id(&self) -> u32 {
        self.item_and_group
    }
}

pub const SLOT_BYTES: u64 = 20;
pub const X_OFFSET: u64 = 0;
pub const ROW_OFFSET: u64 = 4;
pub const GLYPH_AND_WRAP_OFFSET: u64 = 8;
pub const COLOR_OFFSET: u64 = 12;
pub const ITEM_AND_GROUP_OFFSET: u64 = 16;

#[cfg(feature = "wgpu")]
const DERIVED_SLOT_ATTRIBUTES: [wgpu::VertexAttribute; 5] = [
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32,
        offset: X_OFFSET,
        shader_location: 0,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Uint32,
        offset: ROW_OFFSET,
        shader_location: 1,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Uint32,
        offset: GLYPH_AND_WRAP_OFFSET,
        shader_location: 2,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Uint32,
        offset: COLOR_OFFSET,
        shader_location: 3,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Uint32,
        offset: ITEM_AND_GROUP_OFFSET,
        shader_location: 4,
    },
];

/// Instance vertex buffer layout for the GLES 3.1 zero-storage-buffer downlevel
/// path (`VertexStepMode::Instance`, exact same 20 B `DerivedSlot` bytes as
/// desktop `@group(2) @binding(0)`).
#[cfg(feature = "wgpu")]
pub const DERIVED_SLOT_VERTEX_LAYOUT: wgpu::VertexBufferLayout<'static> =
    wgpu::VertexBufferLayout {
        array_stride: SLOT_BYTES,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &DERIVED_SLOT_ATTRIBUTES,
    };

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_slot_size_and_offsets() {
        assert_eq!(std::mem::size_of::<DerivedSlot>(), 20);
        assert_eq!(std::mem::align_of::<DerivedSlot>(), 4);
        assert_eq!(core::mem::offset_of!(DerivedSlot, x) as u64, X_OFFSET);
        assert_eq!(core::mem::offset_of!(DerivedSlot, row) as u64, ROW_OFFSET);
        assert_eq!(
            core::mem::offset_of!(DerivedSlot, glyph_and_wrap) as u64,
            GLYPH_AND_WRAP_OFFSET
        );
        assert_eq!(
            core::mem::offset_of!(DerivedSlot, color) as u64,
            COLOR_OFFSET
        );
        assert_eq!(
            core::mem::offset_of!(DerivedSlot, item_and_group) as u64,
            ITEM_AND_GROUP_OFFSET
        );
    }

    #[test]
    fn encase_bytes_match_bytemuck_and_fields_round_trip() {
        let slot = DerivedSlot::with_item_and_group(
            123.456,
            789,
            100_042,
            517,
            2,
            0x80AD_BEEF,
            item_lane(10),
        );
        let mut buf = Vec::<u8>::new();
        encase::StorageBuffer::new(&mut buf).write(&slot).unwrap();
        assert_eq!(buf.len(), 20);
        assert_eq!(&buf[..], bytemuck::bytes_of(&slot), "DerivedSlot bytes");
        assert_eq!(slot.glyph_id(), 100_042);
        assert_eq!(slot.wrap_segment(), 517);
        assert_eq!(slot.span_cols(), 2);
        assert_eq!(slot.item(), 10);
        assert_eq!(slot.override_idx(), 0);

        let cell = DerivedSlot::cell(18.0, 4, 70_000, 2, 0xFF11_2233, 3);
        assert_eq!(cell.glyph_id(), 70_000);
        assert_eq!(cell.wrap_segment(), 0);
        assert_eq!(cell.span_cols(), 2);
        assert_eq!(cell.item(), 3);

        let blank = DerivedSlot::blank();
        assert_eq!(blank.glyph_id(), 0);
        assert_eq!(blank.span_cols(), 1);

        let shaped_item = ItemParamsGpu::shaped_text(2, 10.0, -20.0, 0.0, 14.0, 18.0, 11.0);
        let grid_item = ItemParamsGpu::terminal(2, 10.0, -20.0, 0.0, 9.0, 18.0, 15.0, 1.5);
        let shaped_slot = DerivedSlot::shaped(42.25, 3, 120_005, 1.25, 0xFFAA_BBCC, 4);
        assert_eq!(shaped_slot.x, 42.25);
        assert_eq!(shaped_slot.row, 3);
        assert_eq!(shaped_slot.glyph_id(), 120_005);
        assert_eq!(shaped_slot.color, 0xFFAA_BBCC);
        assert_eq!(shaped_slot.item(), 4);
        assert_eq!(shaped_slot.override_idx(), 0);
        assert_eq!(
            shaped_slot.unpack_payload(&shaped_item),
            SlotPayload::Shaped {
                vertical_offset_em: 1.25,
            }
        );
        assert_eq!(
            cell.unpack_payload(&grid_item),
            SlotPayload::Grid {
                wrap_segment: 0,
                span_cols: 2,
            }
        );

        buf.clear();
        encase::StorageBuffer::new(&mut buf)
            .write(&shaped_slot)
            .unwrap();
        assert_eq!(buf.len(), 20);
        assert_eq!(
            &buf[..],
            bytemuck::bytes_of(&shaped_slot),
            "shaped DerivedSlot bytes"
        );
    }
}
