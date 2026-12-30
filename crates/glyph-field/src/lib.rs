//! The glyph field's mode-neutral contract.
//!
//! A glyph field is the renderer's per-glyph storage plus the draw that reads
//! it. One unified mode remains ([`GlyphFieldMode::Derived`]): 20 B `DerivedSlot`
//! records serving repos, 3D libraries, agent cards, live terminals, and UI text
//! over one 3-bind-group pipeline layout (`@group(0)` frame/scene, `@group(1)`
//! shared rebindable atlas, `@group(2)` per-chunk) plus a GLES 3.1 downlevel
//! vertex-instance path with zero storage buffers.

mod field;
#[cfg(feature = "wgpu")]
mod field_core;
mod footprint;
mod host_slots;
mod mode;
mod records;
#[cfg(feature = "wgpu")]
mod resources;
#[cfg(feature = "wgpu")]
mod storage;
mod transcode;
#[cfg(feature = "wgpu")]
mod wait;

#[cfg(feature = "wgpu")]
pub use field::GlyphFieldGpu;
pub use field::{split_at_chunks, GlyphField};
#[cfg(feature = "wgpu")]
pub use field_core::{FieldCore, FieldPipelines, FieldShape};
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
#[cfg(feature = "wgpu")]
pub use resources::{
    atlas_layout_entries, chunk_slot_layout_entry, frame_layout_entries, gles_frame_layout_entries,
    DesktopLayouts, FieldAtlasResources, FieldFrameResources, FieldLayouts, FieldTargets,
    GlesFrameResources, PipeMode, SlotChunk, BINDING_ATLAS_CURVES, BINDING_ATLAS_EMOJI_SAMP,
    BINDING_ATLAS_EMOJI_TEX, BINDING_ATLAS_GLYPHMAP, BINDING_ATLAS_PARAMS, BINDING_FRAME_CAMERA,
    BINDING_FRAME_CLIP_BOXES, BINDING_FRAME_GROUPS, BINDING_FRAME_PARAMS, BINDING_SLOTS,
    GROUP_ATLAS, GROUP_CHUNK, GROUP_FRAME, MIN_DESKTOP_STORAGE_BUFFERS,
};
#[cfg(feature = "wgpu")]
pub use storage::{SlotStorage, SyncStats, UploadLabels, SLOT_USAGE, SLOT_USAGE_GLES};
pub use transcode::{transcode_host_slots, SlotRecord, SlotSource, Transcode};
#[cfg(feature = "wgpu")]
pub use wait::{map_read, wait_for};

/// The host-block upload's batch: the staging wgpu holds for an upload in
/// flight is at most two of these (`SlotStorage::from_host_slots`).
pub const UPLOAD_BATCH_BYTES: usize = 256 * 1024 * 1024;
