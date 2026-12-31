//! The glyph field's mode-neutral contract.
//!
//! A glyph field is the renderer's per-glyph storage plus the draw that reads
//! it. One unified mode remains ([`GlyphFieldMode::Derived`]): 20 B `DerivedSlot`
//! records serving repos, 3D libraries, agent cards, live terminals, and UI text
//! over one 3-bind-group pipeline layout (`@group(0)` frame/scene, `@group(1)`
//! shared rebindable atlas, `@group(2)` per-chunk) plus a GLES 3.1 downlevel
//! vertex-instance path with zero storage buffers.

mod field;
mod footprint;
mod host_slots;
mod mode;
mod records;
mod transcode;

pub use field::{split_at_chunks, GlyphField};
pub use footprint::{analytic_source, Footprint};
pub use host_slots::{BlockUploadPlan, HostSlots, ReleasedPatch};
pub use mode::{GlyphFieldMode, ParseGlyphFieldModeError};
pub use records::{
    pack_bbox_u8, pack_glyphmap_texel, EmojiAtlasParams, FieldParams, GlesDrawUniform,
    GlyphInstance, GlyphPlacement, GroupRow, ItemLayout, ItemParamsGpu, LineRecord,
    CLIP_BOX_ID_MAX, EMOJI_NO_CELL, FIELD_FLAG_BAKE_SQRT, FIELD_FLAG_DEBUG_OVERDRAW,
    FIELD_FLAG_TARGET_SRGB, GLYPH_MODE_BITMAP, GLYPH_MODE_BLANK, GLYPH_MODE_INK,
    GLYPH_MODE_OUTLINE, GLYPH_MODE_SPRITE, GLYPH_TEX_WIDTH, ITEM_FLAG_ASPECT_EMOJI,
    ITEM_FLAG_HAS_PAGE, ITEM_FLAG_SHAPED, ITEM_FLAG_TOP_ANCHORED, NO_ITEM,
};
pub use transcode::{transcode_host_slots, SlotRecord, SlotSource, Transcode};

/// The host-block upload's batch: the staging wgpu holds for an upload in
/// flight is at most two of these (`glyph_gpu::SlotStorage::from_host_slots`).
pub const UPLOAD_BATCH_BYTES: usize = 256 * 1024 * 1024;
