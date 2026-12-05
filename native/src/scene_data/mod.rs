//! Plain data records shared by layout, repo, library, spatial_scene,
//! agent_transcript, scene, cli and `glyph_scene`: wire structs, cull/pick
//! descriptors, tint accumulators, mesh/face instances, verbs and prepared
//! frame payloads.
//!
//! Moved out of `glyph_scene` and `cli` so every module below the scene
//! depends on plain data here instead of reaching upward into `glyph_scene`.

pub mod cull;
pub mod frame;
pub mod instance;
pub mod mesh;
pub mod pick;
pub mod tint;
pub mod verb;

pub use cull::{
    BackdropInst, BlockCull, SegCull, BLOCK_CULL_PAD_MAX, BLOCK_CULL_PAD_MIN, GLYPH_CELL_AREA,
    PICK_AABB_PAD_Z, SEG_CULL_PAD_MAX, SEG_CULL_PAD_MIN, SUBSEG_BLOCK_SIZE,
};
pub use frame::{
    ChunkRanges, EnvUniform, FrameCosts, FrameData, FrameSelection, RegionCost, RegionInstance,
    RegionParams, UploadCost,
};
pub(crate) use instance::FrameUniform;
pub use instance::{GlyphInstance, GroupRow, Params};
pub(crate) use mesh::face_instance;
pub use mesh::{FaceSpec, MeshInstance, MeshVertex, UnitMesh};
pub use pick::{PickCommand, PickContext, PickFileInfo, PickGlyph, PickHit};
pub use tint::{seg_tint, srgb_to_linear_table, SegTintAccum};
pub use verb::{parse_verb, FormCmd, LibraryVerb, Page, Verb, VERB_HEADS};
