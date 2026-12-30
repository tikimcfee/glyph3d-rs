//! The unified Derived glyph field — [`glyph_field::GlyphFieldMode::Derived`].
//!
//! Compact 20 B [`DerivedSlot`] per glyph with flat 80 B `ItemParamsGpu`,
//! 3-bind-group desktop pipeline (`@group(0)` frame, `@group(1)` shared atlas,
//! `@group(2)` per-chunk), 4×4 banded 2×2 Lengyel Slug + procedural sprites +
//! sparse color emoji + oriented 3D clip boxes, Apple TBDR analytic footprint,
//! and GLES 3.1 zero-storage-buffer downlevel path.

pub mod derive;
pub mod field;
#[cfg(feature = "wgpu")]
pub mod field_gpu;
pub mod gles;
#[cfg(feature = "wgpu")]
pub mod pipeline;
pub mod slot;
pub mod upload;

pub use derive::{
    decode_vertical_offset_fp14, derive_yz, encode_vertical_offset_fp14, glyph_id_of, item_lane,
    item_of, override_lane, override_of, pack_glyph_and_wrap, pack_row,
    pack_shaped_glyph_and_offset, resolve_group, row_of, span_cols_of, unpack_slot_payload,
    vertical_offset_em_of, wrap_segment_of, x_page_of, SlotPayload, GLYPH_ID_BITS, GLYPH_ID_MAX,
    ITEM_BITS, ITEM_MAX, OVERRIDE_MAX, ROW_BITS, ROW_MAX, SPAN_MAX, SPAN_MIN, SPAN_SHIFT,
    VERTICAL_OFFSET_BITS, VERTICAL_OFFSET_MASK, VERTICAL_OFFSET_MAX_EM, VERTICAL_OFFSET_SHIFT,
    WRAP_BITS, WRAP_MAX, WRAP_SHIFT, X_PAGE_MAX,
};
pub use field::DerivedField;
#[cfg(feature = "wgpu")]
pub use field_gpu::DerivedFieldGpu;
pub use gles::gles_source;
#[cfg(feature = "wgpu")]
pub use pipeline::{
    DerivedPipelines, BINDING_GROUP_OVERRIDES, BINDING_INSTANCES, BINDING_ITEM_TABLE,
    CHUNK_EXTRA_LAYOUT,
};
pub use slot::DerivedSlot;
#[cfg(feature = "wgpu")]
pub use slot::DERIVED_SLOT_VERTEX_LAYOUT;

/// Canonical unified WGSL source (desktop 3-bind-group, hardware derivatives).
pub const GLYPH_FIELD_DERIVED_WGSL: &str = include_str!("../shaders/glyph_field_derived.wgsl");
